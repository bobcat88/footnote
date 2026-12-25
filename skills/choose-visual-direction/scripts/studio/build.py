"""Build a Design Studio page from a config JSON.

usage: python -I build.py <config.json> <out.html>

The config names the project, the preview kind ("app" or "page"), optional preview copy, and 2 to 4
directions, each with an id, a name, a one-line description, the references it came from, a screenshot
path (relative to the config file) and its starting tokens. Images are embedded as data URIs (shrunk with ffmpeg when large), so the
published page is one self-contained file.
"""
import base64, html, json, pathlib, re, shutil, subprocess, sys, tempfile

HERE = pathlib.Path(__file__).parent
TITLE_MARKER = "/*TITLE*/Design Studio"
CONFIG_MARKER = "/*CONFIG*/{}"
MARKER_RE = re.compile(re.escape(TITLE_MARKER) + "|" + re.escape(CONFIG_MARKER))
TOKEN_KEYS = {"theme", "accent", "warmth", "tint", "radius", "density", "scale", "display", "dweight", "body", "motion"}
FONTS = {"Hanken Grotesk", "Geist", "Instrument Sans", "Manrope", "Figtree", "Plus Jakarta Sans", "Sora", "Bricolage Grotesque",
         "DM Sans", "Outfit", "Montserrat", "Fraunces", "Newsreader", "Source Serif 4", "JetBrains Mono"}


def check_tokens(d):
    t = d.get("tokens", {})
    errs = []
    missing = TOKEN_KEYS - set(t)
    if missing: errs.append(f"missing {sorted(missing)}")
    if t.get("theme") not in ("light", "dark"): errs.append("theme must be light or dark")
    if not re.fullmatch(r"#[0-9a-fA-F]{6}", str(t.get("accent", ""))): errs.append("accent must be #rrggbb")
    for k, lo, hi in (("warmth", -1, 1), ("tint", 0, 6), ("radius", 0, 28), ("density", 0.8, 1.3), ("scale", 1.125, 1.5), ("dweight", 100, 900)):
        if not isinstance(t.get(k), (int, float)) or not lo <= t[k] <= hi: errs.append(f"{k} must be a number in [{lo}, {hi}]")
    for k in ("display", "body"):
        if t.get(k) not in FONTS: errs.append(f"{k} must be one of the studio fonts")
    if t.get("motion") not in ("none", "subtle", "lively"): errs.append("motion must be none, subtle or lively")
    return [f"{d.get('id', '?')}: {e}" for e in errs]


def json_for_script(obj):
    return (
        json.dumps(obj)
        .replace("<", "\\u003c")
        .replace("\u2028", "\\u2028")
        .replace("\u2029", "\\u2029")
    )


def embed(path, base):
    base_dir = pathlib.Path(base).resolve()
    raw = pathlib.Path(path)
    if raw.is_absolute() or raw.drive or raw.root:
        sys.exit(f"image path must be relative: {path}")
    p = (base_dir / raw).resolve()  # relative paths resolve from the config's folder
    if not p.is_relative_to(base_dir):
        sys.exit(f"image path escapes config folder: {path}")
    if not p.exists():
        sys.exit(f"image not found: {p}")
    data, mime = p.read_bytes(), "image/png" if p.suffix.lower() == ".png" else "image/jpeg"
    if len(data) > 350_000 and shutil.which("ffmpeg"):
        with tempfile.TemporaryDirectory() as tmp:
            out = pathlib.Path(tmp) / "small.jpg"
            subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(p), "-vf", "scale=1280:-2", "-q:v", "5", str(out)], check=True)
            data, mime = out.read_bytes(), "image/jpeg"
    return f"data:{mime};base64," + base64.b64encode(data).decode()


def main():
    if len(sys.argv) != 3: sys.exit(__doc__)
    src = pathlib.Path(sys.argv[1])
    cfg = json.loads(src.read_text(encoding="utf-8"))
    dirs = cfg.get("directions", [])
    if not 2 <= len(dirs) <= 4: sys.exit("config needs 2 to 4 directions")
    errs = [e for d in dirs for e in check_tokens(d)]
    if errs: sys.exit("invalid tokens:\n  " + "\n  ".join(errs))
    if cfg.get("kind") not in ("app", "page"): sys.exit('kind must be "app" or "page"')
    for d in dirs:
        if d.get("image"): d["image"] = embed(d["image"], src.parent)
    page = (HERE / "studio.template.html").read_text(encoding="utf-8")
    for marker in (TITLE_MARKER, CONFIG_MARKER):
        if marker not in page: sys.exit(f"template marker missing: {marker}")
    replacements = {
        TITLE_MARKER: html.escape((cfg.get("project") or "Design") + " Studio"),
        CONFIG_MARKER: json_for_script(cfg),
    }
    page = MARKER_RE.sub(lambda m: replacements[m.group(0)], page)
    out = pathlib.Path(sys.argv[2])
    out.write_text(page, encoding="utf-8")
    print(f"{out} written: {len(dirs)} directions, {len(page) // 1024} KB")


if __name__ == "__main__":
    main()
