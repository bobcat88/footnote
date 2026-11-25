"""Tests for `scripts/sync_prices.py`: `python scripts/test_sync_prices.py`."""
import json
import tempfile
import unittest
from pathlib import Path

import sync_prices as sp


class SyncPricesTests(unittest.TestCase):
    def test_build_snapshot_filters_normalizes_and_sorts(self):
        raw = {
            "Claude-Sonnet-5-5": {
                "input_cost_per_token": 2e-6,
                "output_cost_per_token": 10e-6,
                "cache_read_input_token_cost": 1e-7,
                "cache_creation_input_token_cost": 2.5e-6,
                "cache_creation_input_token_cost_above_1hr": 4e-6,
            },
            "gpt-6.2-sol": {"input_cost_per_token": 2e-6, "output_cost_per_token": 10e-6},
            "vertex_ai/gemini-4-neon": {
                "input_cost_per_token": 3e-6,
                "output_cost_per_token": 15e-6,
                "cache_read_input_token_cost": 1.5e-7,
            },
            "deepseek/deepseek-v4-pro": {"input_cost_per_token": 1.32e-6, "output_cost_per_token": 3.96e-6},
            "unrelated/model-foo": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
            "gpt-broken": {"input_cost_per_token": -1.0, "output_cost_per_token": 2e-6},
        }
        snap = sp.build_snapshot(raw, synced_at="2026-11-25")
        self.assertEqual(snap["synced_at"], "2026-11-25")
        models = snap["models"]
        self.assertEqual(
            list(models.keys()),
            ["claude-sonnet-5-5", "deepseek/deepseek-v4-pro", "gpt-6.2-sol", "vertex_ai/gemini-4-neon"],
        )
        self.assertEqual(
            models["claude-sonnet-5-5"],
            {"input": 2.0, "write_5m": 2.5, "write_1h": 4.0, "read": 0.1, "output": 10.0},
        )
        self.assertEqual(
            models["gpt-6.2-sol"],
            {"input": 2.0, "write_5m": 2.0, "write_1h": 2.0, "read": 2.0, "output": 10.0},
        )
        self.assertEqual(sp.validate_snapshot(snap), [])

    def test_validate_snapshot_rejects_bad_data(self):
        self.assertTrue(sp.validate_snapshot({"synced_at": "bad", "models": {}}))
        bad_order = {
            "synced_at": "2026-11-25",
            "models": {
                "gpt-6": {"input": 1.0, "write_5m": 1.0, "write_1h": 1.0, "read": 1.0, "output": 2.0},
                "claude-5": {"input": 1.0, "write_5m": 1.0, "write_1h": 1.0, "read": 1.0, "output": 2.0},
            },
        }
        errs = sp.validate_snapshot(bad_order)
        self.assertTrue(any("sorted" in e for e in errs))
        self.assertTrue(any("missing required model families" in e for e in errs))

    def test_cli_round_trip_with_local_input(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            inp = root / "in.json"
            out = root / "out.json"
            inp.write_text(
                json.dumps(
                    {
                        "claude-5": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
                        "gpt-6": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
                        "gemini-4": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
                        "deepseek-v4": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
                    }
                ),
                encoding="utf-8",
            )
            self.assertEqual(sp.main(["--input", str(inp), "--output", str(out), "--date", "2026-11-25"]), 0)
            self.assertEqual(sp.main(["--check", "--output", str(out)]), 0)


if __name__ == "__main__":
    unittest.main()
