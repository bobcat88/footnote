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


if __name__ == "__main__":
    unittest.main()
