---
name: make-launch-video
description: "Use when creating or polishing a short product launch, release, or demo video (10-25 s) locally from real app screenshots, live captures, and brand tokens: storyboards at human reading pace, smooth transitions, balanced audio, zero-dependency video_check.py validation, and mandatory ffmpeg contact-sheet inspection."
license: MIT
---

# Make launch video

## Run
- `python <skills>/make-launch-video/scripts/video-check/video_check.py <video.mp4> [--webp <preview.webp>] [--manifest <sheet_manifest.json>] [--storyboard <beats.json>] [--json]` → reads files only, exit 1 on FAIL. Tests: `python -m unittest discover -s <skills>/make-launch-video/scripts/video-check/tests`.
- Contact sheet: `ffmpeg -i <video.mp4> -vf "fps=<16/duration>,scale=480:-1,tile=4x4" -frames:v 1 <dir>/sheet.png` (optional timestamp overlay via `drawtext`). For V6 `--manifest`, write JSON with `{"provenance": "live"|"simulated", "frames": 16, "sheet": "<dir>/sheet.png"}` (`frames >= 8`, non-empty PNG).

| Id | Check | Level |
|---|---|---|
| V1 | `h264`/`yuv420p`, short side ≥ 720 px (unless `--allow-lowres`), fps ≥ 30 (WARN < 60) | FAIL / WARN |
| V2 | Duration `< 5 s` or `> 60 s` (FAIL); outside `[--min-sec, --max-sec]` default `10–30 s` (WARN) | FAIL / WARN |
| V3 | `|video_dur - audio_dur| > 0.25 s` (FAIL); silent without `--allow-silent` (WARN) | FAIL / WARN |
| V4 | `max_volume > -0.5 dB` clipping (FAIL); LUFS outside `-24..-10` or `LRA < 3.0 LU` (WARN) | FAIL / WARN |
| V5 | Optional `--webp`: animated `webp_anim` and size ≤ `--max-webp-kb` (default `350 KB`) | FAIL |
| V6 | Optional `--manifest`: valid JSON, `provenance` in `live`/`simulated`, ≥ 8 frames, sheet PNG present | FAIL |
| V7 | Optional `--storyboard`: valid intervals, no placeholders/banned hype words, beat dwell floors | FAIL / WARN |

## Workflow
1. **Audit brand & real footage first.** Read `DESIGN.md` / CSS tokens, fonts, and palette bans (e.g., no violet); extract local `.woff2` fonts with `fontTools` when present instead of silent system fallbacks. Use real screenshots, live captures, and receipt-backed metrics only.
2. **Storyboard at human reading pace.** Follow [references/pacing-and-audio.md](references/pacing-and-audio.md): target `12–22 s`, one idea per beat, no internal capture flags (e.g., `1.0×`), no consecutive repeated badges, no hype words (`supercharge`, `revolutionize`, `next-generation`, `seamless`, `unlock`).
3. **Render locally with zero unapproved installs.** Stream raw `rgb24` frames directly to `ffmpeg` (`libx264`, `yuv420p`, `+faststart`) and mux exact frame-matched `48 kHz` stereo WAV (`aac 192k`). Keep git-ignored outputs outside tracked source trees.
4. **Frame live captures cleanly.** Never paste a captured desktop rectangle raw over a contrasting backdrop; wrap it in an intentional rounded viewport bezel with a subtle provenance badge or match and feather edges smoothly.
5. **Transition smoothly & let audio breathe.** Overlap beat transitions (`120–240 ms` cross-dissolve, pan, or zoom) rather than abrupt hard cuts. Space major bass/impact hits to `<= 1` per `1.5–2.0 s`, peak `<= -2.0 dBFS`, `LRA >= 3.5 LU`, target `-18` to `-14 LUFS`.
6. **Verify mechanically & visually.** Run `video_check.py`, generate a 16-tile contact sheet, inspect both the contact sheet (`high` resolution) and multi-frame `.mp4` with `read_file`, fix any clipping/seam/overlap/readability defect once, and re-run checks before reporting.

## Report
- Paths and sizes (`.mp4`, `.webp`, `__sheet.png`, `__storyboard.json`, generator script), exact `video_check.py` summary (`PASS`/`WARN`/`FAIL`), `ffprobe` + loudness (`I`, `LRA`, `max_volume`), provenance (`live` vs `simulated`), and any visual defect found or skipped check.
