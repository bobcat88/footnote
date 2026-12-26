"""Tests for the pure helpers in `scripts/ram_bench.py`: `python -m unittest scripts/test_ram_bench.py`."""
import hashlib
import io
import json
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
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


class CompareFailClosedTests(unittest.TestCase):
    def test_empty_or_incomparable_medians_fail(self):
        row = {"a": {"ws": 20.0, "priv": 10.0}}
        for name, before, after in (
            ("empty", {}, {}),
            ("disjoint", row, {"z": {"ws": 20.0, "priv": 10.0}}),
            ("no values", {"a": {"ws": None}}, {"a": {"ws": None}}),
        ):
            with self.subTest(name):
                report = rb.compare_ram_payloads({"medians_mb": before}, {"medians_mb": after})
                self.assertFalse(report["passed"])
                self.assertEqual(len(report["regressions"]), 1)
                self.assertIn("no comparable state", report["regressions"][0]["message"])
                self.assertNotIn("PASS:", rb.format_ram_compare(report))


class GgufOptionTests(unittest.TestCase):
    """`--model` / `--gguf`, against a fake state folder and a mocked engine run."""

    def setUp(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.root = Path(td.name).resolve()
        self.models = self.root / "models"
        for name, manifest in (("jina-v5-nano", {"runtime": "llama.cpp"}), ("other-gguf", {"runtime": "llama.cpp"}),
                               ("gte-small", {"files": {}})):
            (self.models / name).mkdir(parents=True)
            (self.models / name / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
        plugin = self.root / "plugins" / "gguf-runtime"
        plugin.mkdir(parents=True)
        (plugin / "installed.json").write_text("{}", encoding="utf-8")
        self.engine = self.root / "footnote"
        self.engine.write_bytes(b"engine")

    def run_main(self, *extra):
        row = {"ws": 30.0, "priv": 10.0}
        state = {k: row for k in ("cold", "warm", "proxy", "unloaded")}
        with mock.patch.object(rb, "Bench") as bench, redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()):
            bench.return_value.state_b.return_value = {**state, "exited_after_s": 1.0}
            rc = rb.main(["--engine", str(self.engine), "--models-dir", str(self.models), "--runs", "1", "--only", "b", *extra])
        self.assertEqual(rc, 0)
        return bench.call_args.kwargs, json.loads(out.getvalue())

    def test_default_run_keeps_the_pair_and_the_json_schema(self):
        kwargs, payload = self.run_main()
        self.assertIsNone(kwargs["gguf"])
        self.assertIsNone(kwargs["runtime_dir"])
        self.assertEqual(set(payload), {"platform", "engine_bytes", "engine_sha256", "medians_mb", "runs",
                                        "idle_seconds", "memories"})

    def test_model_flags_select_the_gguf_model_and_only_add_a_key(self):
        _, base = self.run_main()
        for flags, name in ((["--gguf"], "jina-v5-nano"), (["--model", "other-gguf"], "other-gguf"),
                            (["--model", str(self.models / "other-gguf")], "other-gguf")):
            kwargs, payload = self.run_main(*flags)
            self.assertEqual(kwargs["gguf"], self.models / name)
            self.assertEqual(kwargs["runtime_dir"], self.root)
            self.assertEqual(payload["models"], [name])
            self.assertEqual(set(payload), set(base) | {"models"})
            self.assertEqual(rb.flatten_ram_metrics(payload), rb.flatten_ram_metrics(base))

    def test_bad_gguf_configuration_is_refused(self):
        for flags, message in ((["--model", "gte-small"], "not a GGUF model"),
                               (["--model", "missing"], "no readable manifest"),
                               (["--gguf", "--runtime-dir", str(self.models)], "gguf-runtime is not installed"),
                               (["--runtime-dir", str(self.root)], "--runtime-dir needs --model")):
            with self.assertRaises(SystemExit) as cm:
                self.run_main(*flags)
            self.assertIn(message, str(cm.exception))

    def test_bench_writes_one_model_and_keeps_state_in_its_temp_folder(self):
        with mock.patch.object(rb.Bench, "run_cli") as run_cli:
            b = rb.Bench(self.engine, self.models, self.root, 5, gguf=self.models / "jina-v5-nano", runtime_dir=self.root)
        self.addCleanup(shutil.rmtree, b.root, True)
        config = json.loads((b.state / "memory.json").read_text(encoding="utf-8"))
        self.assertEqual(config["models"], [(self.models / "jina-v5-nano").as_posix()])
        self.assertEqual(b.env["FOOTNOTE_STATE_DIR"], str(b.state))
        self.assertEqual(b.env["FOOTNOTE_RUNTIME_DIR"], str(self.root))
        self.assertEqual(run_cli.call_args.args, ("remember", "--model", str(self.models / "jina-v5-nano")))

    def test_warm_row_without_a_loaded_model_is_refused(self):
        rb.check_model_loaded({"ws": 19.0}, {"ws": 200.0})
        with self.assertRaises(SystemExit):
            rb.check_model_loaded({"ws": 19.0}, {"ws": 19.4})


if __name__ == "__main__":
    unittest.main()
