#!/usr/bin/env python3
"""Unit and smoke tests for video_check.py."""

from __future__ import annotations

import io
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPT_DIR))
import video_check as vc  # noqa: E402


class TestVideoCheckRules(unittest.TestCase):
    def test_v1_video_stream_pass_warn_and_fail(self) -> None:
        ok_probe = {
            "streams": [
                {
                    "codec_type": "video",
                    "codec_name": "h264",
                    "pix_fmt": "yuv420p",
                    "width": 1280,
                    "height": 720,
                    "r_frame_rate": "60/1",
                }
            ]
        }
        findings, vs = vc.check_video_stream(ok_probe)
        self.assertIsNotNone(vs)
        self.assertEqual([f["level"] for f in findings], ["PASS"])

        warn_probe = {
            "streams": [
                {
                    "codec_type": "video",
                    "codec_name": "h264",
                    "pix_fmt": "yuv420p",
                    "width": 1280,
                    "height": 720,
                    "r_frame_rate": "30/1",
                }
            ]
        }
        findings, _ = vc.check_video_stream(warn_probe)
        self.assertEqual([f["level"] for f in findings], ["WARN"])

        bad_probe = {
            "streams": [
                {
                    "codec_type": "video",
                    "codec_name": "vp9",
                    "pix_fmt": "yuv444p",
                    "width": 640,
                    "height": 360,
                    "r_frame_rate": "24/1",
                }
            ]
        }
        findings, _ = vc.check_video_stream(bad_probe)
        self.assertEqual(len([f for f in findings if f["level"] == "FAIL"]), 3)

    def test_v2_duration_bounds(self) -> None:
        probe = {"format": {"duration": "7.0"}}
        f_warn, dur = vc.check_duration(probe, {"duration": "7.0"})
        self.assertEqual(dur, 7.0)
        self.assertEqual(f_warn[0]["level"], "WARN")

        f_fail, _ = vc.check_duration({"format": {"duration": "3.5"}}, None)
        self.assertEqual(f_fail[0]["level"], "FAIL")

        f_pass, _ = vc.check_duration({"format": {"duration": "13.5"}}, None)
        self.assertEqual(f_pass[0]["level"], "PASS")

    def test_v3_audio_sync(self) -> None:
        ok_probe = {"streams": [{"codec_type": "audio", "duration": "13.50"}]}
        f_ok, has_a = vc.check_audio_sync(ok_probe, 13.5)
        self.assertTrue(has_a)
        self.assertEqual(f_ok[0]["level"], "PASS")

        drift_probe = {"streams": [{"codec_type": "audio", "duration": "12.90"}]}
        f_drift, _ = vc.check_audio_sync(drift_probe, 13.5)
        self.assertEqual(f_drift[0]["level"], "FAIL")

        f_silent_warn, has_a = vc.check_audio_sync({"streams": []}, 13.5, allow_silent=False)
        self.assertFalse(has_a)
        self.assertEqual(f_silent_warn[0]["level"], "WARN")

        f_silent_ok, _ = vc.check_audio_sync({"streams": []}, 13.5, allow_silent=True)
        self.assertEqual(f_silent_ok[0]["level"], "PASS")

    def test_v4_parse_audio_stats_and_dynamics(self) -> None:
        sample = """
  Integrated loudness:
    I:         -16.7 LUFS
    LRA:         2.9 LU
[Parsed_volumedetect_1 @ 000001] mean_volume: -18.4 dB
[Parsed_volumedetect_1 @ 000001] max_volume: -2.5 dB
"""
        stats = vc.parse_audio_stats(sample)
        self.assertEqual(stats["integrated_lufs"], -16.7)
        self.assertEqual(stats["lra_lu"], 2.9)
        self.assertEqual(stats["max_volume_db"], -2.5)
        findings = vc.check_audio_dynamics(stats)
        self.assertEqual(findings[0]["level"], "WARN")
        self.assertIn("flat", findings[0]["message"])

        clip_findings = vc.check_audio_dynamics(
            {"integrated_lufs": -15.0, "lra_lu": 5.2, "max_volume_db": -0.1}
        )
        self.assertEqual(clip_findings[0]["level"], "FAIL")

        good_findings = vc.check_audio_dynamics(
            {"integrated_lufs": -15.8, "lra_lu": 4.4, "max_volume_db": -2.3}
        )
        self.assertEqual(good_findings[0]["level"], "PASS")

    def test_v5_webp_validation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            wp = Path(tmp) / "preview.webp"
            wp.write_bytes(b"x" * 1024)
            ok = vc.check_webp(wp, {"streams": [{"codec_type": "video", "codec_name": "webp_anim"}]}, max_webp_kb=2.0)
            self.assertEqual(ok[0]["level"], "PASS")

            bad = vc.check_webp(wp, {"streams": [{"codec_type": "video", "codec_name": "webp"}]}, max_webp_kb=0.5)
            self.assertEqual(len([f for f in bad if f["level"] == "FAIL"]), 2)

    def test_v6_manifest_validation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            sheet = base / "sheet.png"
            sheet.write_bytes(b"\x89PNG\r\n\x1a\nfake")
            man = base / "manifest.json"
            man.write_text(
                json.dumps(
                    {
                        "provenance": "simulated",
                        "sampling": {"estimated_frames": 16},
                        "sheet": str(sheet),
                    }
                ),
                encoding="utf-8",
            )
            self.assertEqual(vc.check_manifest(man)[0]["level"], "PASS")

            man.write_text(
                json.dumps({"provenance": "unknown", "sampling": {"estimated_frames": 4}, "sheet": str(base / "no.png")}),
                encoding="utf-8",
            )
            bad = vc.check_manifest(man)
            self.assertEqual(len([f for f in bad if f["level"] == "FAIL"]), 3)

    def test_v7_storyboard_rules(self) -> None:
        good = {
            "beats": [
                {"id": "h1", "kind": "hook", "start_s": 0.0, "end_s": 0.8, "headline": "Clear copy", "copy": ""},
                {"id": "u1", "kind": "ui", "start_s": 0.8, "end_s": 2.4, "headline": "Real view", "copy": "Cited facts"},
                {"id": "o1", "kind": "outro", "start_s": 2.4, "end_s": 4.4, "headline": "Brand", "copy": "Runs locally"},
            ]
        }
        self.assertEqual(vc.check_storyboard(good)[0]["level"], "PASS")

        bad = {
            "beats": [
                {"id": "h1", "kind": "hook", "start_s": 0.0, "end_s": 0.35, "headline": "Supercharge TODO", "copy": ""},
                {"id": "u1", "kind": "ui", "start_s": 0.35, "end_s": 1.1, "headline": "Seamless {{x}}", "copy": ""},
                {"id": "o1", "kind": "outro", "start_s": 1.1, "end_s": 2.2, "headline": "Done", "copy": ""},
            ]
        }
        findings = vc.check_storyboard(bad)
        fails = [f for f in findings if f["level"] == "FAIL"]
        self.assertGreaterEqual(len(fails), 6, findings)

    @unittest.skipUnless(shutil.which("ffmpeg") and shutil.which("ffprobe"), "ffmpeg/ffprobe not installed")
    def test_end_to_end_cli_smoke(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            mp4 = Path(tmp) / "smoke.mp4"
            sb = Path(tmp) / "storyboard.json"
            sb.write_text(
                json.dumps(
                    {
                        "duration_s": 6.0,
                        "beats": [
                            {"id": "b1", "kind": "hook", "start_s": 0.0, "end_s": 1.2, "headline": "Hello", "copy": ""},
                            {"id": "b2", "kind": "ui", "start_s": 1.2, "end_s": 4.0, "headline": "View", "copy": "Fact"},
                            {"id": "b3", "kind": "outro", "start_s": 4.0, "end_s": 6.0, "headline": "End", "copy": ""},
                        ],
                    }
                ),
                encoding="utf-8",
            )
            cmd = [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=#09120b:s=1280x720:r=60:d=6.0",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=6.0,volume=0.25",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
                str(mp4),
            ]
            subprocess.run(cmd, check=True)
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = vc.main([str(mp4), "--storyboard", str(sb), "--min-sec", "5", "--max-sec", "15", "--json"])
            self.assertEqual(rc, 0, buf.getvalue())
            data = json.loads(buf.getvalue())
            self.assertEqual(data["summary"]["fail"], 0)
            self.assertEqual(data["summary"]["pass"], 4)


if __name__ == "__main__":
    unittest.main()
