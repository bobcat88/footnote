#!/usr/bin/env python3
"""Unit tests for scripts/eval_fr_en_memory.py."""
from __future__ import annotations

import math
import unittest
from pathlib import Path
from unittest import mock

import eval_fr_en_memory as ev


class EvalFrEnMemoryTests(unittest.TestCase):
    def test_hybrid_accepts_an_empty_project_scope(self) -> None:
        dataset = {
            "memories": [{"id": "m1", "scope": "other"}],
            "queries": [{
                "id": "q1", "query": "example", "project": "empty",
                "category": "abstention_wrong_scope", "expect_abstain": True,
                "relevant": {},
            }],
        }
        manifest = {"dataset_id": "test", "sha256": "test"}
        empty = {
            "memories": [], "candidates": 0, "lexical_fallback": False, "with_vectors": 0,
        }
        with (
            mock.patch.object(ev, "ingest_corpus", return_value={}),
            mock.patch.object(ev, "run_cli", side_effect=[{}, empty, empty]),
        ):
            result = ev.run_mode(Path(__file__), dataset, manifest, "hybrid", [Path("model")], 10, True)

        self.assertTrue(result["determinism"]["identical_rankings"])
        self.assertEqual(result["metrics"]["abstention"]["abstain_raw"], 1.0)

    def test_frozen_dataset_verifies_cleanly(self) -> None:
        dataset, manifest = ev.load_and_verify()
        self.assertEqual(manifest["dataset_id"], "fr_en_memory_eval_v1")
        self.assertEqual(len(dataset["queries"]), 150)
        self.assertEqual(manifest["counts"]["answerable_queries"], 120)
        self.assertEqual(manifest["counts"]["abstention_queries"], 30)

    def test_ndcg_recall_mrr_and_any_all_exact(self) -> None:
        qrels = {"a": 2, "b": 1}
        ranking = ["x", "b", "a"]
        # DCG = 0 + 1/log2(3) + 2/log2(4); IDCG = 2/log2(2) + 1/log2(3)
        expected_ndcg = (1.0 / math.log2(3) + 2.0 / math.log2(4)) / (2.0 + 1.0 / math.log2(3))
        self.assertAlmostEqual(ev.ndcg_at_k(ranking, qrels, 10), expected_ndcg, places=6)
        self.assertAlmostEqual(ev.recall_at_k(ranking, qrels, 2), 0.5, places=6)
        self.assertAlmostEqual(ev.recall_at_k(ranking, qrels, 3), 1.0, places=6)
        self.assertAlmostEqual(ev.mrr_at_k(ranking, qrels, 10), 0.5, places=6)
        self.assertEqual(ev.recall_any_all_at_k(ranking, qrels, 1), (0.0, 0.0))
        self.assertEqual(ev.recall_any_all_at_k(ranking, qrels, 2), (1.0, 0.0))
        self.assertEqual(ev.recall_any_all_at_k(ranking, qrels, 3), (1.0, 1.0))

    def test_auroc_perfect_inverted_and_tied(self) -> None:
        self.assertAlmostEqual(ev.auroc([0.8, 0.9], [0.2, 0.4]), 1.0, places=6)
        self.assertAlmostEqual(ev.auroc([0.2, 0.3], [0.8, 0.9]), 0.0, places=6)
        self.assertAlmostEqual(ev.auroc([0.5, 0.5], [0.5, 0.5]), 0.5, places=6)
        self.assertIsNone(ev.auroc([], [0.5]))

    def test_evaluate_predictions_tracks_leaks_and_operating_points(self) -> None:
        dataset = {
            "default_project": "footnote",
            "memories": [
                {"id": "m-old", "text": "old", "kind": "fact", "scope": "footnote", "observed_at": "2026-11-01"},
                {"id": "m-1", "text": "new", "kind": "fact", "scope": "footnote", "observed_at": "2026-11-02", "supersedes_id": "m-old"},
                {"id": "m-nw", "text": "other", "kind": "fact", "scope": "northwind", "observed_at": "2026-11-02"},
            ],
            "queries": [
                {"id": "q1", "query": "test fr", "project": "footnote", "category": "fr_pure", "expect_abstain": False, "relevant": {"m-1": 2}},
                {"id": "q2", "query": "oov", "project": "footnote", "category": "abstention_oov", "expect_abstain": True, "relevant": {}},
                {"id": "q3", "query": "scope", "project": "footnote", "category": "abstention_wrong_scope", "expect_abstain": True, "relevant": {}},
            ],
        }
        preds = {
            "q1": [{"mem_id": "m-1", "score": 1.2, "dense_cosine": 0.72}],
            "q2": [{"mem_id": "m-1", "score": 0.4, "dense_cosine": 0.48}],
            "q3": [],
        }
        out = ev.evaluate_predictions(dataset, preds)
        self.assertEqual(out["answerable"]["any@1"], 1.0)
        self.assertEqual(out["safety"]["scope_leak_queries"], 0)
        self.assertEqual(out["safety"]["superseded_leak_queries"], 0)
        self.assertAlmostEqual(out["abstention"]["abstain_raw"], 0.5, places=6)
        self.assertAlmostEqual(out["abstention"]["top1_cosine_auroc"], 1.0, places=6)
        op_55 = next(p for p in out["abstention"]["operating_points"] if p["cos_floor"] == 0.55)
        self.assertEqual(op_55["abstain_rate"], 1.0)
        self.assertEqual(op_55["gated_any@5"], 1.0)


if __name__ == "__main__":
    unittest.main()
