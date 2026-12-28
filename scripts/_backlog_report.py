"""Text tables and the offline HTML matrix."""

from __future__ import annotations

import html
import json
import math
import re
from collections import defaultdict
from urllib.parse import quote

from _backlog_model import ScoredIssue
from _backlog_tiers import load_ladders, propose_tier, tier_agreement


def format_issue_table(items: list[ScoredIssue], include_status: bool = False) -> str:
    if not items:
        return "No matching issues."
    cols = f"{'#':>4}  {'Score':>5}  {'Val':>3} {'Spd':>3} {'Conf':4} {'Unb':>3}  {'Area':15}"
    if include_status:
        cols += f"  {'Status':11}"
    cols += "  Title"
    lines = [cols, "-" * max(78, len(cols))]
    for it in items:
        val_s = str(it.val) if it.val is not None else "-"
        spd_s = str(it.spd) if it.spd is not None else "-"
        conf_s = (it.conf or "-")[:4]
        unb_s = f"+{it.unblocks}" if it.unblocks else "-"
        row = f"#{it.number:<4} {it.score:>5.2f}  {val_s:>3} {spd_s:>3} {conf_s:4} {unb_s:>3}  {it.area:15}"
        if include_status:
            row += f"  {it.status:11}"
        dep_note = f" (deps: {','.join('#' + str(d) for d in it.open_deps)})" if it.open_deps else ""
        lines.append(f"{row}  {it.title}{dep_note}")
    return "\n".join(lines)


def format_wave_table(wave: list[dict]) -> str:
    if not wave:
        return "No runnable issues available for a wave."
    header = (
        f"{'Slot':9}  {'#':>4}  {'Score':>5}  {'Val':>3} {'Spd':>3} {'Conf':4}  "
        f"{'Area':15}  {'Tier':10}  {'Provider / Model':32}  Title"
    )
    lines = [header, "-" * len(header)]
    for entry in wave:
        it: ScoredIssue = entry["issue"]
        tier_s = entry.get("tier") or "-"
        model_s = f"{entry['proposed_provider']}/{entry['proposed_model']}" if entry.get("proposed_model") else "-"
        lines.append(
            f"{entry['slot']:9}  #{it.number:<4} {it.score:>5.2f}  {it.val:>3} {it.spd:>3} "
            f"{(it.conf or '-'):4}  {it.area:15}  {tier_s:10}  {model_s:32}  {it.title}"
        )
    return "\n".join(lines)


def format_tiers_table(
    items: list[ScoredIssue],
    ladders: dict | None = None,
    labels: dict[int, str] | None = None,
    blast: dict[int, int] | None = None,
    seats: tuple[str, ...] | None = None,
) -> str:
    if not items:
        return "No matching issues."
    active_ladders = ladders if ladders is not None else load_ladders()
    blast_map = blast or {}
    header = (
        f"{'#':>4}  {'Tier':10}  {'Floor':5}  {'Blast':>5}  {'Spd':>3} {'Conf':4}  {'Area':15}  "
        f"{'Provider / Model':32}  {'Reason':28}  {'Owner':10}  Title"
    )
    owner_labels = labels or {}
    lines = [header, "-" * len(header)]
    for it in items:
        prop = propose_tier(it, ladders=active_ladders, seats=seats, blast_radius=blast_map.get(it.number))
        spd_s = str(it.spd) if it.spd is not None else "-"
        conf_s = (it.conf or "-")[:4]
        floor_s = "yes" if prop.floor else "-"
        blast_s = str(prop.blast_radius) if prop.blast_radius is not None else "-"
        pm_s = f"{prop.provider}/{prop.model}"
        lines.append(
            f"#{it.number:<4} {prop.tier:10}  {floor_s:5}  {blast_s:>5}  {spd_s:>3} {conf_s:4}  {it.area:15}  "
            f"{pm_s:32}  {prop.reason[:28]:28}  {owner_labels.get(it.number, '-'):10}  {it.title}"
        )
    agree, reviewed = tier_agreement(items, owner_labels, active_ladders, blast=blast_map)
    if reviewed:
        lines.append(f"Owner-reviewed: {reviewed} of {len(items)}; proposal agrees on {agree} ({agree / reviewed:.0%}).")
    else:
        lines.append(f"Owner-reviewed: 0 of {len(items)}; record corrections in docs/routing/tier-labels.json.")
    return "\n".join(lines)


def _safe_http_url(url: str) -> str:
    """Return url if it uses http/https, else empty string (blocks javascript:/data:)."""
    cleaned = (url or "").strip()
    return cleaned if re.match(r"^https?://", cleaned, re.IGNORECASE) else ""


def build_html_report(repo: str, scored: list[ScoredIssue], wave: list[dict]) -> str:
    """Render a self-contained offline 2D Value x Speed scatter matrix HTML report."""
    scored = [it for it in scored if not it.confidential]
    wave = [entry for entry in wave if not entry["issue"].confidential]
    wave_slots = {entry["issue"].number: entry["slot"] for entry in wave}
    payload = []
    for it in scored:
        if it.val is None or it.spd is None:
            continue
        # Deterministic micro-jitter inside grid cell so identical (spd, val) coordinates separate cleanly
        angle = ((it.number * 2654435761) % 360) * (math.pi / 180.0)
        ring = 0.09 + 0.08 * ((it.number % 3) / 2.0)
        jx = round(math.cos(angle) * ring, 3)
        jy = round(math.sin(angle) * ring, 3)
        payload.append(
            {
                "number": it.number,
                "title": it.title,
                "url": _safe_http_url(it.url),
                "area": it.area,
                "val": it.val,
                "spd": it.spd,
                "jx": jx,
                "jy": jy,
                "conf": it.conf or "med",
                "score": it.score,
                "status": it.status,
                "unblocks": it.unblocks,
                "open_deps": it.open_deps,
                "slot": wave_slots.get(it.number),
            }
        )

    wave_cards = []
    for entry in wave:
        it: ScoredIssue = entry["issue"]
        slot_cls = "bet" if entry["slot"] == "Big Bet" else "qw"
        href = html.escape(_safe_http_url(it.url) or f"https://gitlab.com/{quote(repo, safe='/')}/-/issues/{it.number}", quote=True)
        wave_cards.append(
            f'<a class="wcard {slot_cls}" href="{href}" target="_blank" rel="noopener">'
            f'<div class="wmeta"><span class="badge {slot_cls}">{html.escape(entry["slot"])}</span>'
            f'<span class="area">{html.escape(it.area)}</span><span class="sc">{it.score:.2f}</span></div>'
            f'<div class="wtitle">#{it.number} {html.escape(it.title)}</div>'
            f'<div class="wsub">val:{it.val} &middot; spd:{it.spd} &middot; conf:{html.escape(it.conf or "-")}</div>'
            f"</a>"
        )

    areas = sorted({row["area"] for row in payload})
    area_opts = "".join(f'<option value="{html.escape(a)}">{html.escape(a)}</option>' for a in areas)
    data_json = json.dumps(payload, ensure_ascii=False).replace("</", "<\\/")
    repo_esc = html.escape(repo)
    counts = defaultdict(int)
    for it in scored:
        counts[it.status] += 1

    return f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Backlog Matrix — {repo_esc}</title>
<style>
  :root {{ --bg:#0d1117; --card:#161b22; --line:#30363d; --fg:#e6edf3; --muted:#8b949e;
           --qw:#2ea44f; --bet:#a371f7; --run:#58a6ff; --blk:#f85149; --man:#d29922; --def:#6e7681; }}
  * {{ box-sizing:border-box; }}
  body {{ margin:0; padding:24px; background:var(--bg); color:var(--fg); font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif; }}
  .wrap {{ max-width:1180px; margin:0 auto; }}
  h1 {{ margin:0 0 6px; font-size:22px; }}
  .sub {{ color:var(--muted); margin-bottom:18px; }}
  .wave {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(240px,1fr)); gap:12px; margin-bottom:20px; }}
  .wcard {{ display:block; text-decoration:none; color:inherit; background:var(--card); border:1px solid var(--line); border-radius:10px; padding:12px 14px; transition:border-color .15s; }}
  .wcard:hover {{ border-color:var(--run); }}
  .wcard.qw {{ border-left:3px solid var(--qw); }}
  .wcard.bet {{ border-left:3px solid var(--bet); }}
  .wmeta {{ display:flex; align-items:center; gap:8px; margin-bottom:6px; font-size:12px; }}
  .badge {{ padding:2px 7px; border-radius:999px; font-weight:600; color:#fff; }}
  .badge.qw {{ background:var(--qw); }}
  .badge.bet {{ background:var(--bet); }}
  .area {{ color:var(--muted); }}
  .sc {{ margin-left:auto; font-weight:700; font-variant-numeric:tabular-nums; }}
  .wtitle {{ font-weight:600; margin-bottom:4px; }}
  .wsub {{ font-size:12px; color:var(--muted); }}
  .panel {{ background:var(--card); border:1px solid var(--line); border-radius:10px; padding:16px; margin-bottom:20px; }}
  .controls {{ display:flex; flex-wrap:wrap; gap:10px; align-items:center; margin-bottom:12px; }}
  .controls select, .controls button {{ background:#0d1117; color:var(--fg); border:1px solid var(--line); border-radius:6px; padding:5px 10px; cursor:pointer; }}
  .controls button.active {{ border-color:var(--run); color:var(--run); }}
  .grid {{ display:grid; grid-template-columns:minmax(0,1fr) 310px; gap:16px; align-items:start; }}
  @media (max-width:900px) {{ .grid {{ grid-template-columns:1fr; }} }}
  svg {{ width:100%; height:auto; display:block; background:#0b0f14; border-radius:8px; border:1px solid var(--line); }}
  .detail {{ background:#0b0f14; border:1px solid var(--line); border-radius:8px; padding:14px; min-height:220px; }}
  .detail h3 {{ margin:0 0 8px; font-size:15px; }}
  .legend {{ display:flex; flex-wrap:wrap; gap:14px; margin-top:10px; font-size:12px; color:var(--muted); }}
  .dot-lbl i {{ display:inline-block; width:10px; height:10px; border-radius:50%; margin-right:5px; vertical-align:middle; }}
  table {{ width:100%; border-collapse:collapse; font-size:13px; }}
  th, td {{ text-align:left; padding:8px 10px; border-bottom:1px solid var(--line); }}
  th {{ color:var(--muted); font-weight:600; }}
  td.num {{ text-align:right; font-variant-numeric:tabular-nums; }}
  a.ilink {{ color:var(--run); text-decoration:none; }}
  a.ilink:hover {{ text-decoration:underline; }}
</style>
</head>
<body>
<div class="wrap">
  <h1>Backlog Priority Matrix — {repo_esc}</h1>
  <div class="sub">Score = Value &times; Speed &times; Confidence &times; Unblock Bonus &middot; Runnable: {counts['runnable']} &middot; Dep-blocked: {counts['dep-blocked']} &middot; Blocked: {counts['blocked']} &middot; Manual: {counts['manual']} &middot; Deferred: {counts['deferred']} &middot; Untriaged: {counts['untriaged']}</div>

  <h2>Recommended 4-Worker Wave (3 Quick Wins + 1 Big Bet)</h2>
  <div class="wave">{"".join(wave_cards) or "<div class='sub'>No runnable items found.</div>"}</div>

  <div class="panel">
    <div class="controls">
      <span>Status:</span>
      <button class="active" data-st="all">All</button>
      <button data-st="runnable">Runnable</button>
      <button data-st="blocked">Blocked</button>
      <button data-st="manual">Manual</button>
      <button data-st="deferred">Deferred</button>
      <label style="margin-left:auto">Area: <select id="areaSel"><option value="all">All areas</option>{area_opts}</select></label>
    </div>
    <div class="grid">
      <div>
        <svg id="mx" viewBox="0 0 760 480" role="img" aria-label="Value vs Speed Backlog Matrix"></svg>
        <div class="legend">
          <span class="dot-lbl"><i style="background:var(--qw)"></i>Wave Quick Win</span>
          <span class="dot-lbl"><i style="background:var(--bet)"></i>Wave Big Bet</span>
          <span class="dot-lbl"><i style="background:var(--run)"></i>Runnable</span>
          <span class="dot-lbl"><i style="background:var(--blk)"></i>Blocked / Dep-blocked</span>
          <span class="dot-lbl"><i style="background:var(--man)"></i>Manual</span>
          <span class="dot-lbl"><i style="background:var(--def)"></i>Deferred</span>
        </div>
      </div>
      <div class="detail" id="detail"><h3>Hover or click a point</h3><p class="sub">Top-right = Quick Wins (high value, fast). Top-left = Strategic Big Bets (high value, slower).</p></div>
    </div>
  </div>

  <div class="panel">
    <h2>Ranked Scored Issues</h2>
    <table>
      <thead><tr><th>#</th><th style="text-align:right">Score</th><th style="text-align:right">Val</th><th style="text-align:right">Spd</th><th>Conf</th><th>Area</th><th>Status</th><th>Title</th></tr></thead>
      <tbody id="rows"></tbody>
    </table>
  </div>
</div>
<script>
const ITEMS = {data_json};
const SVG_NS = "http://www.w3.org/2000/svg";
const M = {{ l:58, r:24, t:26, b:52, w:760, h:480 }};
const px = x => M.l + ((x - 0.5) / 5.0) * (M.w - M.l - M.r);
const py = y => M.h - M.b - ((y - 0.5) / 5.0) * (M.h - M.t - M.b);
let curSt = "all", curArea = "all";

function colorFor(d) {{
  if (d.slot === "Quick Win") return "var(--qw)";
  if (d.slot === "Big Bet") return "var(--bet)";
  if (d.status === "runnable") return "var(--run)";
  if (d.status === "blocked" || d.status === "dep-blocked") return "var(--blk)";
  if (d.status === "manual") return "var(--man)";
  return "var(--def)";
}}

function matches(d) {{
  if (curArea !== "all" && d.area !== curArea) return false;
  if (curSt === "all") return true;
  if (curSt === "blocked") return d.status === "blocked" || d.status === "dep-blocked";
  return d.status === curSt;
}}

function render() {{
  const svg = document.getElementById("mx");
  svg.innerHTML = "";
  const add = (tag, attrs, txt) => {{
    const el = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
    if (txt !== undefined) el.textContent = txt;
    svg.appendChild(el);
    return el;
  }};

  for (let i = 1; i <= 5; i++) {{
    add("line", {{ x1:px(i), y1:py(0.5), x2:px(i), y2:py(5.5), stroke:"#21262d" }});
    add("line", {{ x1:px(0.5), y1:py(i), x2:px(5.5), y2:py(i), stroke:"#21262d" }});
    add("text", {{ x:px(i), y:M.h - 24, fill:"#8b949e", "text-anchor":"middle", "font-size":12 }}, String(i));
    add("text", {{ x:36, y:py(i) + 4, fill:"#8b949e", "text-anchor":"end", "font-size":12 }}, String(i));
  }}
  add("text", {{ x:(M.l + M.w - M.r)/2, y:M.h - 6, fill:"#8b949e", "text-anchor":"middle", "font-size":12 }}, "Implementation Speed (1 = XL -> 5 = Quick)");
  add("text", {{ x:14, y:(M.t + M.h - M.b)/2, fill:"#8b949e", "text-anchor":"middle", "font-size":12, transform:`rotate(-90 14 ${{(M.t + M.h - M.b)/2}})` }}, "Expected Value (1 -> 5)");

  // Quadrant labels
  add("text", {{ x:px(4.9), y:py(5.32), fill:"#2ea44f", "text-anchor":"end", "font-size":11, opacity:0.85 }}, "QUICK WINS");
  add("text", {{ x:px(0.7), y:py(5.32), fill:"#a371f7", "text-anchor":"start", "font-size":11, opacity:0.85 }}, "BIG BETS");

  // Iso-score contours (val * spd = C)
  for (const iso of [8, 12, 16, 20]) {{
    let pts = [];
    for (let x = 0.6; x <= 5.45; x += 0.15) {{
      const y = iso / x;
      if (y >= 0.6 && y <= 5.45) pts.push(`${{pts.length ? "L" : "M"}}${{px(x).toFixed(1)}},${{py(y).toFixed(1)}}`);
    }}
    if (pts.length > 1) {{
      add("path", {{ d:pts.join(" "), fill:"none", stroke:"#30363d", "stroke-dasharray":"4 4" }});
      add("text", {{ x:px(Math.min(5.35, iso / 1.15)), y:py(Math.max(1.15, iso / 5.35)) - 4, fill:"#6e7681", "font-size":10 }}, `s=${{iso}}`);
    }}
  }}

  const vis = ITEMS.filter(matches);
  for (const d of vis) {{
    const cx = px(d.spd + d.jx);
    const cy = py(d.val + d.jy);
    const r = d.slot ? 8 : (d.unblocks ? 6.5 : 5.5);
    const c = add("circle", {{
      cx, cy, r, fill:colorFor(d), stroke:d.slot ? "#fff" : "#0d1117", "stroke-width":d.slot ? 1.8 : 1,
      opacity:d.status === "deferred" ? 0.45 : 0.92, style:"cursor:pointer"
    }});
    c.addEventListener("mouseenter", () => showDetail(d));
    c.addEventListener("click", () => {{ const u = safeUrl(d.url); if (u) window.open(u, "_blank", "noopener"); }});
    if (d.slot) add("text", {{ x:cx, y:cy - 11, fill:"#e6edf3", "text-anchor":"middle", "font-size":10, "font-weight":700 }}, `#${{d.number}}`);
  }}

  const tbody = document.getElementById("rows");
  tbody.innerHTML = vis.map(d => {{
    const url = escHtml(safeUrl(d.url) || "#");
    const slotTag = d.slot ? ` <strong>[${{escHtml(d.slot)}}]</strong>` : "";
    return `<tr><td><a class="ilink" href="${{url}}" target="_blank" rel="noopener">#${{d.number}}</a></td>`
      + `<td class="num"><b>${{d.score.toFixed(2)}}</b></td><td class="num">${{d.val}}</td><td class="num">${{d.spd}}</td>`
      + `<td>${{escHtml(d.conf)}}</td><td>${{escHtml(d.area)}}</td><td>${{escHtml(d.status)}}${{slotTag}}</td><td>${{escHtml(d.title)}}</td></tr>`;
  }}).join("");
}}

function escHtml(s) {{
  return String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;").replace(/'/g, "&#39;");
}}
function safeUrl(u) {{
  return typeof u === "string" && /^https?:\\/\\//i.test(u.trim()) ? u.trim() : "";
}}

function showDetail(d) {{
  const deps = d.open_deps.length ? `<br>Open deps: ${{d.open_deps.map(x => "#" + x).join(", ")}}` : "";
  const slot = d.slot ? `<br>Wave slot: <b>${{escHtml(d.slot)}}</b>` : "";
  const safe = safeUrl(d.url);
  document.getElementById("detail").innerHTML = `
    <h3>#${{d.number}} — ${{escHtml(d.title)}}</h3>
    <div style="font-size:13px;line-height:1.7">
      Score: <b>${{d.score.toFixed(2)}}</b> (val:${{d.val}} &times; spd:${{d.spd}} &times; ${{escHtml(d.conf)}}${{d.unblocks ? " &times; unblock+" + d.unblocks : ""}})<br>
      Area: <b>${{escHtml(d.area)}}</b><br>Status: <b>${{escHtml(d.status)}}</b>${{slot}}${{deps}}<br>
      ${{safe ? `<a class="ilink" href="${{escHtml(safe)}}" target="_blank" rel="noopener">Open on GitLab &rarr;</a>` : ""}}
    </div>`;
}}

document.querySelectorAll(".controls button[data-st]").forEach(btn => {{
  btn.addEventListener("click", () => {{
    document.querySelectorAll(".controls button[data-st]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active");
    curSt = btn.dataset.st;
    render();
  }});
}});
document.getElementById("areaSel").addEventListener("change", e => {{ curArea = e.target.value; render(); }});
render();
</script>
</body>
</html>
"""
