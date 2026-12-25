#!/usr/bin/env python3
"""Zero-dependency validator for short product launch and demo videos.

Checks V1-V7 using local ffprobe/ffmpeg only (Python 3.10+ stdlib):
  V1: Video codec/pixel format/resolution/fps
  V2: Duration pacing bounds
  V3: Audio/video sync
  V4: Audio peak headroom and EBU R128 loudness dynamics (I, LRA)
  V5: Optional WebP animated preview format & byte budget (--webp)
  V6: Optional motion_sheet.py JSON manifest & contact sheet (--manifest)
  V7: Optional storyboard JSON dwell floors, placeholders, hype words (--storyboard)
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

PLACEHOLDER_RE = re.compile(r"\{\{|\bTODO\b|\bTBD\b|\blorem\s+ipsum\b", re.IGNORECASE)
BANNED_HYPE_RE = re.compile(
    r"\b(?:supercharge|revolutionize|next-generation|seamless|unlock)\b",
    re.IGNORECASE,
)
MEAN_VOL_RE = re.compile(r"mean_volume:\s*(-?\d+(?:\.\d+)?)\s*dB")
MAX_VOL_RE = re.compile(r"max_volume:\s*(-?\d+(?:\.\d+)?)\s*dB")
LUFS_I_RE = re.compile(r"Integrated loudness:.*?^\s*I:\s*(-?\d+(?:\.\d+)?)\s*LUFS", re.S | re.M)
LRA_RE = re.compile(r"^\s*LRA:\s*(-?\d+(?:\.\d+)?)\s*LU\b", re.M)


def finding(rule_id: str, level: str, message: str) -> dict[str, str]:
    return {"id": rule_id, "level": level, "message": message}


def parse_fps(raw: str | None) -> float:
    if not raw:
        return 0.0
    if "/" in raw:
        num_s, den_s = raw.split("/", 1)
        try:
            num, den = float(num_s), float(den_s)
            return num / den if den != 0 else 0.0
        except ValueError:
            return 0.0
    try:
        return float(raw)
    except ValueError:
        return 0.0


def parse_float(raw: Any, default: float = 0.0) -> float:
    try:
        return float(raw)
    except (TypeError, ValueError):
        return default


def parse_audio_stats(stderr_text: str) -> dict[str, float | None]:
    def _match_float(pattern: re.Pattern[str]) -> float | None:
        m = pattern.search(stderr_text)
        return float(m.group(1)) if m else None

    return {
        "integrated_lufs": _match_float(LUFS_I_RE),
        "lra_lu": _match_float(LRA_RE),
        "mean_volume_db": _match_float(MEAN_VOL_RE),
        "max_volume_db": _match_float(MAX_VOL_RE),
    }


def run_ffprobe(path: Path) -> dict[str, Any]:
    cmd = [
        "ffprobe",
        "-v",
        "error",
        "-show_entries",
        "stream=index,codec_type,codec_name,pix_fmt,width,height,r_frame_rate,duration,sample_rate,channels",
        "-show_entries",
        "format=duration,size,bit_rate",
        "-of",
        "json",
        str(path),
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        raise RuntimeError(res.stderr.strip() or f"ffprobe failed with exit {res.returncode}")
    return json.loads(res.stdout)


def run_audio_probe(path: Path) -> dict[str, float | None]:
    cmd = [
        "ffmpeg",
        "-hide_banner",
        "-i",
        str(path),
        "-af",
        "ebur128=framelog=quiet,volumedetect",
        "-f",
        "null",
        "-",
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        raise RuntimeError(res.stderr.strip() or f"ffmpeg audio probe failed with exit {res.returncode}")
    return parse_audio_stats(res.stderr)


def check_video_stream(
    probe: dict[str, Any],
    *,
    allow_lowres: bool = False,
) -> tuple[list[dict[str, str]], dict[str, Any] | None]:
    streams = probe.get("streams") or []
    vstream = next((s for s in streams if s.get("codec_type") == "video"), None)
    if vstream is None:
        return [finding("V1", "FAIL", "No video stream found.")], None

    results: list[dict[str, str]] = []
    codec = str(vstream.get("codec_name") or "")
    pix_fmt = str(vstream.get("pix_fmt") or "")
    width = int(vstream.get("width") or 0)
    height = int(vstream.get("height") or 0)
    fps = parse_fps(str(vstream.get("r_frame_rate") or ""))
    short_side = min(width, height)

    if codec != "h264" or pix_fmt != "yuv420p":
        results.append(
            finding("V1", "FAIL", f"Expected h264/yuv420p, got {codec or 'unknown'}/{pix_fmt or 'unknown'}.")
        )
    if not allow_lowres and short_side < 720:
        results.append(finding("V1", "FAIL", f"Resolution {width}x{height} has short side < 720 px."))
    if fps < 30.0:
        results.append(finding("V1", "FAIL", f"Frame rate {fps:.2f} fps is below 30 fps."))
    elif fps < 59.5:
        results.append(finding("V1", "WARN", f"Frame rate {fps:.2f} fps is below 60 fps target."))

    if not results:
        results.append(finding("V1", "PASS", f"{codec}/{pix_fmt}, {width}x{height}, {fps:.2f} fps."))
    return results, vstream


def check_duration(
    probe: dict[str, Any],
    vstream: dict[str, Any] | None,
    *,
    min_sec: float = 10.0,
    max_sec: float = 30.0,
) -> tuple[list[dict[str, str]], float]:
    fmt = probe.get("format") or {}
    vid_dur = parse_float(vstream.get("duration") if vstream else None)
    if vid_dur <= 0.0:
        vid_dur = parse_float(fmt.get("duration"))
    if vid_dur < 5.0 or vid_dur > 60.0:
        return [finding("V2", "FAIL", f"Duration {vid_dur:.2f} s is outside hard bounds 5.0-60.0 s.")], vid_dur
    if vid_dur < min_sec or vid_dur > max_sec:
        return (
            [finding("V2", "WARN", f"Duration {vid_dur:.2f} s is outside target {min_sec:.1f}-{max_sec:.1f} s.")],
            vid_dur,
        )
    return [finding("V2", "PASS", f"Duration {vid_dur:.2f} s (target {min_sec:.1f}-{max_sec:.1f} s).")], vid_dur


def check_audio_sync(
    probe: dict[str, Any],
    video_dur: float,
    *,
    allow_silent: bool = False,
) -> tuple[list[dict[str, str]], bool]:
    streams = probe.get("streams") or []
    astream = next((s for s in streams if s.get("codec_type") == "audio"), None)
    if astream is None:
        if allow_silent:
            return [finding("V3", "PASS", "Silent video allowed by --allow-silent.")], False
        return [finding("V3", "WARN", "No audio stream present (pass --allow-silent if intended).")], False

    audio_dur = parse_float(astream.get("duration"))
    if audio_dur <= 0.0:
        audio_dur = parse_float((probe.get("format") or {}).get("duration"))
    drift = abs(video_dur - audio_dur)
    if drift > 0.25:
        return (
            [finding("V3", "FAIL", f"Audio/video drift {drift:.3f} s exceeds 0.250 s (v={video_dur:.3f}s, a={audio_dur:.3f}s).")],
            True,
        )
    return [finding("V3", "PASS", f"Audio synced (v={video_dur:.3f}s, a={audio_dur:.3f}s, drift={drift:.3f}s).")], True


def check_audio_dynamics(stats: dict[str, float | None]) -> list[dict[str, str]]:
    results: list[dict[str, str]] = []
    max_vol = stats.get("max_volume_db")
    lufs = stats.get("integrated_lufs")
    lra = stats.get("lra_lu")

    if max_vol is not None and max_vol > -0.5:
        results.append(finding("V4", "FAIL", f"Audio peaks at {max_vol:.1f} dB (clipping risk > -0.5 dB)."))
    if lufs is not None and (lufs < -24.0 or lufs > -10.0):
        results.append(finding("V4", "WARN", f"Integrated loudness {lufs:.1f} LUFS is outside -24.0..-10.0 LUFS."))
    if lra is not None and lra < 3.0:
        results.append(finding("V4", "WARN", f"Loudness range {lra:.1f} LU is flat (< 3.0 LU)."))

    if not results:
        summary = (
            f"I={lufs:.1f} LUFS" if lufs is not None else "I=n/a",
            f"LRA={lra:.1f} LU" if lra is not None else "LRA=n/a",
            f"peak={max_vol:.1f} dB" if max_vol is not None else "peak=n/a",
        )
        results.append(finding("V4", "PASS", ", ".join(summary) + "."))
    return results


def check_webp(webp_path: Path, webp_probe: dict[str, Any], *, max_webp_kb: float = 350.0) -> list[dict[str, str]]:
    if not webp_path.is_file():
        return [finding("V5", "FAIL", f"WebP file not found: {webp_path}")]
    streams = webp_probe.get("streams") or []
    wstream = next((s for s in streams if s.get("codec_type") == "video"), None)
    codec = str(wstream.get("codec_name") or "") if wstream else ""
    size_kb = webp_path.stat().st_size / 1024.0

    results: list[dict[str, str]] = []
    if codec != "webp_anim":
        results.append(finding("V5", "FAIL", f"Expected animated webp_anim, got {codec or 'unknown'}."))
    if size_kb > max_webp_kb:
        results.append(finding("V5", "FAIL", f"WebP size {size_kb:.1f} KB exceeds {max_webp_kb:.1f} KB limit."))
    if not results:
        results.append(finding("V5", "PASS", f"Animated WebP ({size_kb:.1f} KB <= {max_webp_kb:.1f} KB)."))
    return results


def check_manifest(manifest_path: Path) -> list[dict[str, str]]:
    if not manifest_path.is_file():
        return [finding("V6", "FAIL", f"Manifest not found: {manifest_path}")]
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        return [finding("V6", "FAIL", f"Invalid manifest JSON: {exc}")]

    results: list[dict[str, str]] = []
    prov = data.get("provenance")
    if prov not in {"live", "simulated"}:
        results.append(finding("V6", "FAIL", f"Manifest provenance must be 'live' or 'simulated', got {prov!r}."))

    sampling = data.get("sampling") or {}
    est_frames = int(sampling.get("estimated_frames") or data.get("frames") or 0)
    if est_frames < 8:
        results.append(finding("V6", "FAIL", f"Contact sheet has {est_frames} frames (< 8 required)."))

    sheet_raw = data.get("sheet")
    sheet_path = Path(str(sheet_raw)) if sheet_raw else None
    if sheet_path is None or not sheet_path.is_file() or sheet_path.stat().st_size == 0:
        results.append(finding("V6", "FAIL", f"Contact sheet PNG missing or empty: {sheet_raw!r}."))

    if not results:
        results.append(finding("V6", "PASS", f"provenance={prov}, frames={est_frames}, sheet verified."))
    return results


def check_storyboard(data: dict[str, Any]) -> list[dict[str, str]]:
    beats = data.get("beats")
    if not isinstance(beats, list) or not beats:
        return [finding("V7", "FAIL", "Storyboard must contain a non-empty 'beats' list.")]

    results: list[dict[str, str]] = []
    for idx, beat in enumerate(beats):
        bid = str(beat.get("id") or f"beat-{idx + 1}")
        kind = str(beat.get("kind") or "ui").lower()
        start_s = parse_float(beat.get("start_s"), -1.0)
        end_s = parse_float(beat.get("end_s"), -1.0)
        if start_s < 0.0 or end_s <= start_s:
            results.append(finding("V7", "FAIL", f"Beat {bid!r} has invalid interval {start_s}..{end_s} s."))
            continue
        dur = end_s - start_s

        text = f"{beat.get('headline', '')} {beat.get('copy', '')}"
        ph = PLACEHOLDER_RE.search(text)
        if ph:
            results.append(finding("V7", "FAIL", f"Beat {bid!r} contains placeholder token {ph.group(0)!r}."))
        hype = BANNED_HYPE_RE.search(text)
        if hype:
            results.append(finding("V7", "FAIL", f"Beat {bid!r} contains banned hype word {hype.group(0)!r}."))

        if kind == "hook" and dur < 0.55:
            results.append(finding("V7", "FAIL", f"Hook beat {bid!r} dwell {dur:.2f} s is below 0.55 s floor."))
        elif kind in {"ui", "live"}:
            if dur < 0.95:
                results.append(finding("V7", "FAIL", f"Beat {bid!r} ({kind}) dwell {dur:.2f} s is below 0.95 s floor."))
            elif dur < 1.20:
                results.append(finding("V7", "WARN", f"Beat {bid!r} ({kind}) dwell {dur:.2f} s is below 1.20 s target."))
        elif kind == "outro":
            if dur < 1.40:
                results.append(finding("V7", "FAIL", f"Outro beat {bid!r} dwell {dur:.2f} s is below 1.40 s floor."))
            elif dur < 1.80:
                results.append(finding("V7", "WARN", f"Outro beat {bid!r} dwell {dur:.2f} s is below 1.80 s target."))

    if not results:
        results.append(finding("V7", "PASS", f"{len(beats)} beats passed dwell and copy checks."))
    return results


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Validate short product launch videos (V1-V7).")
    parser.add_argument("video", type=Path, help="Path to the .mp4 video file.")
    parser.add_argument("--webp", type=Path, default=None, help="Optional animated WebP preview path.")
    parser.add_argument("--manifest", type=Path, default=None, help="Optional motion_sheet.py manifest JSON.")
    parser.add_argument("--storyboard", type=Path, default=None, help="Optional storyboard JSON.")
    parser.add_argument("--min-sec", type=float, default=10.0, help="Target minimum duration in seconds.")
    parser.add_argument("--max-sec", type=float, default=30.0, help="Target maximum duration in seconds.")
    parser.add_argument("--max-webp-kb", type=float, default=350.0, help="Maximum WebP size in KB.")
    parser.add_argument("--allow-lowres", action="store_true", help="Allow short side < 720 px.")
    parser.add_argument("--allow-silent", action="store_true", help="Allow missing audio stream without WARN.")
    parser.add_argument("--json", action="store_true", dest="as_json", help="Emit JSON output.")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    findings: list[dict[str, str]] = []

    if not args.video.is_file():
        findings.append(finding("V1", "FAIL", f"Video file not found: {args.video}"))
        audio_stats: dict[str, float | None] = {}
    else:
        try:
            probe = run_ffprobe(args.video)
        except (OSError, RuntimeError, json.JSONDecodeError) as exc:
            findings.append(finding("V1", "FAIL", f"Unable to probe video: {exc}"))
            probe = {}
        v_findings, vstream = check_video_stream(probe, allow_lowres=args.allow_lowres)
        findings.extend(v_findings)
        d_findings, vid_dur = check_duration(probe, vstream, min_sec=args.min_sec, max_sec=args.max_sec)
        findings.extend(d_findings)
        a_findings, has_audio = check_audio_sync(probe, vid_dur, allow_silent=args.allow_silent)
        findings.extend(a_findings)
        audio_stats = {}
        if has_audio:
            try:
                audio_stats = run_audio_probe(args.video)
                findings.extend(check_audio_dynamics(audio_stats))
            except (OSError, RuntimeError) as exc:
                findings.append(finding("V4", "FAIL", f"Unable to analyze audio loudness: {exc}"))

    if args.webp is not None:
        if not args.webp.is_file():
            findings.append(finding("V5", "FAIL", f"WebP file not found: {args.webp}"))
        else:
            try:
                wprobe = run_ffprobe(args.webp)
                findings.extend(check_webp(args.webp, wprobe, max_webp_kb=args.max_webp_kb))
            except (OSError, RuntimeError, json.JSONDecodeError) as exc:
                findings.append(finding("V5", "FAIL", f"Unable to probe WebP: {exc}"))

    if args.manifest is not None:
        findings.extend(check_manifest(args.manifest))

    if args.storyboard is not None:
        if not args.storyboard.is_file():
            findings.append(finding("V7", "FAIL", f"Storyboard not found: {args.storyboard}"))
        else:
            try:
                sb_data = json.loads(args.storyboard.read_text(encoding="utf-8"))
                findings.extend(check_storyboard(sb_data))
            except (OSError, json.JSONDecodeError) as exc:
                findings.append(finding("V7", "FAIL", f"Invalid storyboard JSON: {exc}"))

    fail_count = sum(1 for f in findings if f["level"] == "FAIL")
    warn_count = sum(1 for f in findings if f["level"] == "WARN")
    pass_count = sum(1 for f in findings if f["level"] == "PASS")

    payload = {
        "video": str(args.video),
        "summary": {"pass": pass_count, "warn": warn_count, "fail": fail_count},
        "audio_stats": audio_stats,
        "findings": findings,
    }

    if args.as_json:
        print(json.dumps(payload, indent=2))
    else:
        for item in findings:
            print(f"[{item['level']}] {item['id']}: {item['message']}")
        print(f"SUMMARY PASS={pass_count} WARN={warn_count} FAIL={fail_count}")

    return 1 if fail_count > 0 else 0


if __name__ == "__main__":
    sys.exit(main())
