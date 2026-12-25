---
skill_hash: f3e17a803d7df633
reviewed: 2026-12-25
proof_status: measured
---
# make-launch-video: sources

Maintainer file, not synced to agents.

## References
- W3C WCAG 2.2: [2.3.1 Three Flashes or Below Threshold](https://www.w3.org/WAI/WCAG22/Understanding/three-flashes-or-below-threshold.html)
- EBU Tech 3341 / R128 loudness metering: [EBU Loudness](https://tech.ebu.ch/publications/r128)
- FFmpeg filters (`ebur128`, `volumedetect`, `libx264`, `libwebp`): [FFmpeg Filters Documentation](https://ffmpeg.org/ffmpeg-filters.html)
- Material Design motion easing and duration tokens: [Material Motion](https://m3.material.io/styles/motion/easing-and-duration/tokens-specs)
- fontTools variable font instancer: [fontTools Documentation](https://fonttools.readthedocs.io/en/latest/varLib/instancer.html)

## Field evidence
- 2026-12-25 evaluation of AlphaBar's initial 7.0 s launch video (`alphabar-launch-7s.mp4`, `1280×720`, `60 fps`, `h264`/`yuv420p`, `aac 48 kHz`):
  - Hook beats lasted `0.35 s` each; Settings Widgets lasted `0.32 s` and Light Glass Dock `0.33 s`, making copy and dense charts unreadable on a single watch.
  - All scene cuts were hard cuts with zero overlapping dissolve or camera continuity.
  - Raw spliced desktop capture (`live-island-morph.mp4`) showed a contrasting slate rectangle over the violet backdrop at `00:03.333`.
  - Audio (`ebur128` + `volumedetect`) measured `I: -16.7 LUFS`, `LRA: 2.9 LU` (flat from 11 bass hits in 7.0 s), and `max_volume: -2.5 dB`.
  - Copy included internal fixture flag `"1.0×"` and repeated `"TOP-EDGE ISLAND"` / `"NATIVE DIRECTCOMPOSITION"` across consecutive beats.
  - `video_check.py` baseline result: `4 PASS / 2 WARN / 0 FAIL` (`WARN V2: 7.00 s` outside `10.0–30.0 s`; `WARN V4: LRA 2.9 LU < 3.0 LU`).
- 2026-12-25 measured `video_check.py` verification after skill authoring (both rendered locally at `1280×720`, `60 fps`, `h264`/`yuv420p`, `aac 48 kHz`):
  - `alphabar-launch-v2.mp4` (`13.50 s`, `810` frames, `5,404,136 B`): `7 PASS / 0 WARN / 0 FAIL` (`I=-17.3 LUFS`, `LRA=5.2 LU`, `peak=-2.4 dB`, WebP `154.3 KB <= 165.0 KB`, `16`-tile `simulated` sheet, `10` storyboard beats).
  - `footnote-launch-14s.mp4` (`14.00 s`, `840` frames, `2,456,304 B`, built end-to-end following synced `make-launch-video` + all 3 `.woff2` fonts instanced via `fontTools`): `7 PASS / 0 WARN / 0 FAIL` (`I=-15.7 LUFS`, `LRA=6.1 LU`, `peak=-4.8 dB`, WebP `162.0 KB <= 165.0 KB`, `16`-tile `simulated` sheet, `7` storyboard beats).
