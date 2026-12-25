"""Tests for the pure helpers in `scripts/ram_bench.py`: `python -m unittest scripts/test_ram_bench.py`."""
import hashlib
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ram_bench as rb


SAMPLE_STATUS = """\
Name:\tfootnote
State:\tS (sleeping)
Pid:\t4242
VmHWM:\t  744244 kB
VmRSS:\t  523368 kB
RssAnon:\t  491008 kB
RssFile:\t   32360 kB
"""

SAMPLE_SMAPS_ROLLUP = """\
55c914000000-7ffd00000000 ---p 00000000 00:00 0                          [rollup]
Rss:               68844 kB
Pss:               61340 kB
Shared_Clean:       3584 kB
Shared_Dirty:       9688 kB
Private_Clean:       388 kB
Private_Dirty:     55184 kB
"""


class LinuxProcParseTests(unittest.TestCase):
    def test_parse_proc_status(self):
        self.assertEqual(rb.parse_proc_status(SAMPLE_STATUS), (523368 * 1024, 491008 * 1024))
        self.assertEqual(rb.parse_proc_status("VmRSS:\t  16000 kB\n"), (16000 * 1024, 0))
        self.assertIsNone(rb.parse_proc_status("Name:\tfootnote\nVmHWM:\t 100 kB\n"))
        self.assertIsNone(rb.parse_proc_status("VmRSS:\tnot-a-number kB\n"))

    def test_parse_proc_smaps_rollup(self):
        self.assertEqual(rb.parse_proc_smaps_rollup(SAMPLE_SMAPS_ROLLUP), (68844 * 1024, 55184 * 1024))
        self.assertIsNone(rb.parse_proc_smaps_rollup("Rss: 68844 kB\nPss: 61340 kB\n"))
        self.assertIsNone(rb.parse_proc_smaps_rollup("Private_Dirty: 55184 kB\n"))

    def test_mem_linux_prefers_smaps_rollup_and_falls_back_to_status(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            p1 = root / "101"
            p1.mkdir()
            (p1 / "smaps_rollup").write_text(SAMPLE_SMAPS_ROLLUP, encoding="utf-8")
            (p1 / "status").write_text(SAMPLE_STATUS, encoding="utf-8")
            self.assertEqual(rb.mem_linux(101, proc_root=root), (68844 * 1024, 55184 * 1024))

            p2 = root / "102"
            p2.mkdir()
            (p2 / "status").write_text(SAMPLE_STATUS, encoding="utf-8")
            self.assertEqual(rb.mem_linux(102, proc_root=root), (523368 * 1024, 491008 * 1024))

            p3 = root / "103"
            p3.mkdir()
            (p3 / "smaps_rollup").write_text("Rss: 12000 kB\n", encoding="utf-8")
            (p3 / "status").write_text(SAMPLE_STATUS, encoding="utf-8")
            self.assertEqual(rb.mem_linux(103, proc_root=root), (523368 * 1024, 491008 * 1024))

            self.assertIsNone(rb.mem_linux(999, proc_root=root))


class ProvenanceAndPlatformTests(unittest.TestCase):
    def test_sha256_file_and_assert_not_sha256(self):
        with tempfile.TemporaryDirectory() as td:
            f = Path(td) / "dummy-footnote"
            data = b"footnote-ram-bench-binary-bytes" * 4096
            f.write_bytes(data)
            expected = hashlib.sha256(data).hexdigest()

            digest, size = rb.sha256_file(f)
            self.assertEqual(digest, expected)
            self.assertEqual(size, len(data))

            with self.assertRaises(SystemExit) as cm:
                rb.main(["--engine", str(f), "--runs", "0", "--only", "", "--assert-not-sha256", expected.upper()])
            self.assertIn("matches excluded digest", str(cm.exception))

            self.assertEqual(rb.check_engine_binary(f, "0" * 64), (expected, len(data)))

    def test_tray_returns_none_on_non_windows(self):
        with mock.patch.object(rb.os, "name", "posix"):
            self.assertIsNone(rb.tray())


class EnvSeedAndCompareTests(unittest.TestCase):
    def test_build_bench_env_strips_footnote_vars_and_pins_cpu_unless_overridden(self):
        base = {
            "PATH": "/usr/bin",
            "FOOTNOTE_MODELS_DIR": "/real/models",
            "FOOTNOTE_PLUGINS_DIR": "/real/plugins",
            "FOOTNOTE_RUNTIME_DIR": "/real/runtime",
            "FOOTNOTE_STATE_DIR": "/real/state",
            "FOOTNOTE_DB": "/real/mem.db",
        }
        env = rb.build_bench_env(Path("/tmp/isolated"), base_env=base)
        self.assertEqual(env["PATH"], "/usr/bin")
        self.assertEqual(env["FOOTNOTE_STATE_DIR"], str(Path("/tmp/isolated")))
        self.assertEqual(env["FOOTNOTE_NO_LIVE_FETCH"], "1")
        self.assertEqual(env["FOOTNOTE_EMBED_DEVICE"], "cpu")
        self.assertNotIn("FOOTNOTE_MODELS_DIR", env)
        self.assertNotIn("FOOTNOTE_PLUGINS_DIR", env)
        self.assertNotIn("FOOTNOTE_RUNTIME_DIR", env)
        self.assertNotIn("FOOTNOTE_DB", env)

        # Explicit inherited FOOTNOTE_EMBED_DEVICE override is preserved.
        env_inherited = rb.build_bench_env(
            Path("/tmp/isolated"),
            base_env={**base, "FOOTNOTE_EMBED_DEVICE": "cuda"},
        )
        self.assertEqual(env_inherited["FOOTNOTE_EMBED_DEVICE"], "cuda")
        self.assertNotIn("FOOTNOTE_MODELS_DIR", env_inherited)
        self.assertNotIn("FOOTNOTE_PLUGINS_DIR", env_inherited)
        self.assertNotIn("FOOTNOTE_RUNTIME_DIR", env_inherited)

        # Explicit CLI override wins over inherited value.
        env_cli = rb.build_bench_env(
            Path("/tmp/isolated"),
            base_env={**base, "FOOTNOTE_EMBED_DEVICE": "cuda"},
            embed_device="directml",
        )
        self.assertEqual(env_cli["FOOTNOTE_EMBED_DEVICE"], "directml")

    def test_build_seed_memories_scales_deterministically(self):
        m5 = rb.build_seed_memories(5)
        self.assertEqual(len(m5), 5)
        self.assertEqual(m5[0]["kind"], "fact")

        m20 = rb.build_seed_memories(20)
        self.assertEqual(len(m20), 20)
        self.assertEqual(m20[:5], m5)
        self.assertEqual(len({m["text"] for m in m20}), 20)

    def test_compare_subcommand_flags_ws_and_priv_regressions(self):
        import io
        import json
        from contextlib import redirect_stdout

        before = {
            "medians_mb": {
                "a": {"ws": 20.0, "priv": 10.0},
                "b": {"cold": {"ws": 15.0, "priv": 8.0}, "warm": {"ws": 100.0, "priv": 80.0}, "exited_after_s": 10.1},
                "e": {"embed": {"ws": 200.0, "priv": 150.0, "seconds": 2.5}},
            }
        }
        after_ok = {
            "medians_mb": {
                "a": {"ws": 21.0, "priv": 10.5},
                "b": {"cold": {"ws": 15.5, "priv": 8.2}, "warm": {"ws": 104.0, "priv": 84.0}, "exited_after_s": 10.2},
                "e": {"embed": {"ws": 205.0, "priv": 155.0, "seconds": 2.4}},
            }
        }
        after_bad = {
            "medians_mb": {
                "a": {"ws": 20.0, "priv": 10.0},
                "b": {"cold": {"ws": 15.0, "priv": 8.0}, "warm": {"ws": 125.0, "priv": 95.0}},
                "e": {"embed": {"ws": 200.0, "priv": 150.0}},
            }
        }

        with tempfile.TemporaryDirectory() as td:
            p_before = Path(td) / "before.json"
            p_ok = Path(td) / "ok.json"
            p_bad = Path(td) / "bad.json"
            p_before.write_text(json.dumps(before), encoding="utf-8")
            p_ok.write_text(json.dumps(after_ok), encoding="utf-8")
            p_bad.write_text(json.dumps(after_bad), encoding="utf-8")

            buf_ok = io.StringIO()
            with redirect_stdout(buf_ok):
                rc_ok = rb.main(["compare", str(p_before), str(p_ok), "--max-regression-pct", "10"])
            self.assertEqual(rc_ok, 0)
            self.assertIn("PASS:", buf_ok.getvalue())

            buf_bad = io.StringIO()
            with redirect_stdout(buf_bad):
                rc_bad = rb.main(["compare", str(p_before), str(p_bad), "--max-regression-pct", "10", "--json"])
            self.assertEqual(rc_bad, 1)
            parsed = json.loads(buf_bad.getvalue())
            self.assertFalse(parsed["passed"])
            flagged = {(r["metric"], r["field"]) for r in parsed["regressions"]}
            self.assertEqual(flagged, {("b.warm", "ws"), ("b.warm", "priv")})


if __name__ == "__main__":
    unittest.main()
