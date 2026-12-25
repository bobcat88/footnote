# Pacing, Transitions, Framing, Typography, and Audio Guide

Reference details for `make-launch-video`, loaded when storyboarding or polishing a launch video.

## 1. Human-Paced Dwell Floors

Fast "viral-hook" cuts (`0.30–0.35 s`) force viewers to pause or replay. Keep beats readable at first watch:

| Beat kind | Recommended dwell | Minimum (WARN) | Hard floor (FAIL in `video_check.py`) |
|---|---:|---:|---:|
| `hook` (short statement, 2–5 words) | `0.70–1.20 s` | `0.55 s` | `0.55 s` |
| `ui` (headline + tightly cropped app view) | `1.50–2.80 s` | `1.20 s` | `0.95 s` |
| `live` (real interaction morph or recording) | `1.60–3.00 s` | `1.20 s` | `0.95 s` |
| `outro` (wordmark + tagline + CTA/specs) | `1.80–2.60 s` | `1.80 s` | `1.40 s` |
| Total video length | `12–22 s` | `< 10 s` or `> 30 s` | `< 5 s` or `> 60 s` |

Keep each scene to **one message** plus one visual operation (reveal, pan, zoom, or compare). If a beat shows multiple tabs or charts, extend dwell or split it rather than cramming extra copy.

## 2. Transition Continuity

- Use `120–240 ms` overlapping transitions between beats: cross-dissolve, gentle camera pan/zoom (`1.00 -> 1.06`), or subtle dip-to-glow.
- Avoid raw `if/elif` hard cuts between unrelated layouts or bright/dark themes.
- Avoid strobe flashing (> 3 flashes/sec exceeds safe photosensitivity thresholds).

## 3. Framing Real Screenshots & Live Captures

- Crop tightly around actual UI bounds (`root_bounds` JSON or non-background pixels) so dense controls stay legible on a `1280×720` canvas.
- **Aspect-matched bezel framing:** Avoid fit-cover cropping wide UI screenshots into taller bezels; match the bezel aspect ratio to the tight UI crop and reserve safe inner margin for gentle zoom/pan so leftmost titles, sidebars, or bottom legends never clip.
- **Live footage seam rule:** When compositing a screen recording whose desktop background differs from the video canvas, frame it inside a rounded viewport bezel (`1 px` specular rim, soft drop shadow, crisp micro-badge such as `LIVE CAPTURE · 3440×1440`) or feather/color-match its outer margins. Never leave a sharp rectangular background mismatch floating over a contrasting gradient.
- **Animated WebP preview budgets:** Drifting ambient dots and fine grain inflate `libwebp` byte size at `10 fps`. When targeting strict `< 165–200 KB` inline preview budgets, downscale first, run a quality ladder with `-preset picture`, and optionally add mild temporal denoise (`hqdn3d`) on the preview encode only.
- Pair live captures with honest provenance labels (`live` vs `simulated` / `composite`).

## 4. Authentic Brand Typography & Color

- Read `DESIGN.md` and CSS custom properties before picking colors, radii, or backgrounds. Respect explicit palette bans (for example, "no violet").
- Prefer the product's actual font files. When a web app ships self-hosted `.woff2` variable fonts, decode static TTF instances locally with Python `fontTools` + `brotli` (`TTFont` + `varLib.instancer.instantiateVariableFont`) into the git-ignored output folder instead of silently substituting system defaults.
- Maintain contrast ≥ 4.5:1 for captions/badges and ≥ 3:1 for display headlines.

## 5. Audio Design & Loudness Targets

- Synthesize or source exact frame-matched audio (`total_samples == round(fps_duration * 48000)`), `48 kHz` stereo WAV encoded to `aac 192k`.
- Pace major sub-bass/impact hits sparsely (`<= 1` hit per `1.5–2.0 s`), reserving risers and crystalline lockup chimes for major section transitions so the mix breathes dynamically.
- **Targets (EBU R128 / `ffmpeg` `ebur128` + `volumedetect`):**
  - Integrated loudness (`I`): editorial sweet spot `-18` to `-14 LUFS` (`video_check.py` `V4` widens its WARN band to `-24..-10 LUFS` to accommodate quieter narration or ambient mixes)
  - Loudness Range (`LRA`): editorial target `>= 3.5 LU` (`V4` warns below `3.0 LU`, where mixes start sounding flat and metronomic)
  - Peak (`max_volume`): `<= -2.0 dBFS` (hard clip fail above `-0.5 dBFS`)

## 6. Copy & Truth Rules

- Quote only receipt-backed metrics with dataset and scope next to the claim (e.g., `LongMemEval-S: 97.8% any@5 · n=500`).
- Remove internal fixture jargon (`1.0×`, `pass-2`, test-harness names) and avoid repeating the same badge string across consecutive beats.
- Never use hype filler: `supercharge`, `revolutionize`, `next-generation`, `seamless`, `unlock`.
- Never include placeholders: `{{`, `TODO`, `TBD`, `lorem ipsum`.

## 7. Storyboard JSON Schema (`--storyboard`)

```json
{
  "duration_s": 13.5,
  "beats": [
    {
      "id": "hook-1",
      "kind": "hook",
      "start_s": 0.0,
      "end_s": 0.7,
      "headline": "WINDOWS 11",
      "copy": ""
    }
  ]
}
```
