"""The user wiki (docs/wiki/): its rules, and the copy CI publishes to the GitLab wiki with each release.

    python scripts/check_wiki.py               the structure rules (scripts/check.sh, every push)
    python scripts/check_wiki.py --release     plus: no draft page and no stub (the release pipeline's plan job)
    python scripts/check_wiki.py build --ref vX.Y.Z --base-url URL --out DIR
                                               the pages as the wiki shows them (scripts/publish_wiki.sh, the wiki:verify job)

docs/wiki/ is the source of truth; the GitLab wiki is a copy, overwritten at each release, so it always matches the latest
release. A page is `docs/wiki/<Slug>.md`; `home.md` is the wiki's home and `_sidebar.md` its navigation. README.md is
the authors' note and is not published. Authors write ordinary relative links (`Memory.md`, `../OPERATIONS.md`), which
scripts/check_repo_hygiene.py already checks; `build` turns a page link into its wiki slug and any other repository path
into a link pinned to the release tag.

Rules: the required pages exist; the sidebar links every page and nothing else. With --release: no page carries the
draft marker and every page has a title and some body.
"""
import argparse
import posixpath
import re
import shutil
import sys
import urllib.parse
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WIKI = "docs/wiki"
HOME = "home"
SIDEBAR = "_sidebar"
NOT_PUBLISHED = {"README"}
REQUIRED = ("home", "Install-and-update", "Connect-your-agent", "Privacy-and-data", "Troubleshooting-and-FAQ")
DRAFT = "<!-- wiki:draft -->"
MIN_WORDS = 60

FENCE = re.compile(r"^[ \t]*(`{3,}|~{3,})")
# An inline link or image: ](dest) or ](<dest> "title"). Reference definitions are not used in the wiki.
LINK = re.compile(r"(!?)\[((?:[^\[\]]|\[[^\]]*\])*)\]\((<[^>]*>|[^\s)]+)((?:\s+\"[^\"]*\")?)\)")
SCHEME = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")
# Forms the publisher does not rewrite, so they are refused: reference definitions, and titles other than "double".
REF_DEF = re.compile(r"^ {0,3}\[[^\]]+\]:\s*\S")
ODD_TITLE = re.compile(r"\]\([^)\s]+\s+['(]")


def pages(root: Path = ROOT) -> dict[str, Path]:
    """Slug -> file for every published page (the sidebar included)."""
    folder = root / WIKI
    if not folder.is_dir():
        return {}
    return {p.stem: p for p in sorted(folder.glob("*.md")) if p.stem not in NOT_PUBLISHED}


def _outside_fences(text: str):
    """Yield (line_index, line) for lines outside fenced code blocks."""
    fence = ""
    for i, line in enumerate(text.split("\n")):
        m = FENCE.match(line)
        if fence:
            if m and m.group(1)[0] == fence[0] and len(m.group(1)) >= len(fence) and not line[m.end():].strip():
                fence = ""
            continue
        if m:
            fence = m.group(1)
            continue
        yield i, line


def links(text: str) -> list[str]:
    """Link destinations outside code, in order."""
    out = []
    for _, line in _outside_fences(text):
        for m in LINK.finditer(re.sub(r"`[^`]*`", "", line)):
            out.append(m.group(3).strip("<>"))
    return out


def _page_target(dest: str, known: dict[str, Path]) -> str | None:
    """The slug a relative link points at, if it is a published page."""
    if not dest or dest.startswith(("#", "/")) or SCHEME.match(dest):
        return None
    path = posixpath.normpath(urllib.parse.unquote(dest.split("#", 1)[0].split("?", 1)[0]))
    if "/" in path or not path.endswith(".md"):
        return None
    slug = path[:-3]
    return slug if slug in known else None


def body_words(text: str) -> int:
    """Words outside headings, HTML comments and code blocks."""
    text = re.sub(r"<!--.*?-->", "", text, flags=re.S)
    lines = [line for _, line in _outside_fences(text) if not line.lstrip().startswith("#")]
    return len(re.findall(r"[A-Za-z0-9']+", " ".join(lines)))


def problems(root: Path = ROOT, release: bool = False) -> list[str]:
    """Every rule the wiki breaks; empty when it passes."""
    known = pages(root)
    if not known:
        return [f"{WIKI}/ has no pages"]
    out = [f"{WIKI}/{slug}.md is missing (a required page)" for slug in REQUIRED if slug not in known]
    if SIDEBAR not in known:
        out.append(f"{WIKI}/{SIDEBAR}.md is missing (the wiki's navigation)")
    else:
        linked = {_page_target(d, known) or d for d in links(known[SIDEBAR].read_text(encoding="utf-8"))}
        for slug in known:
            if slug != SIDEBAR and slug not in linked:
                out.append(f"{WIKI}/{slug}.md is not in {SIDEBAR}.md")
        for dest in sorted(linked - set(known)):
            if not SCHEME.match(dest):
                out.append(f"{SIDEBAR}.md links {dest}, which is not a page in {WIKI}/")
    for slug, path in known.items():
        for i, line in _outside_fences(path.read_text(encoding="utf-8")):
            line = re.sub(r"`[^`]*`", "", line)
            if REF_DEF.match(line) or ODD_TITLE.search(line):
                out.append(f"{WIKI}/{slug}.md:{i + 1}: use an inline link with a \"double-quoted\" title, if any")
    if release:
        for slug, path in known.items():
            if slug == SIDEBAR:
                continue
            text = path.read_text(encoding="utf-8")
            if DRAFT in text:
                out.append(f"{WIKI}/{slug}.md is still a draft (remove {DRAFT} once it is written)")
            elif not re.search(r"^# \S", text, re.M):
                out.append(f"{WIKI}/{slug}.md has no '# ' title")
            elif body_words(text) < MIN_WORDS:
                out.append(f"{WIKI}/{slug}.md has under {MIN_WORDS} words of body: a stub")
    return out


def rewrite(text: str, page: str, known: dict[str, Path], base_url: str, ref: str, root: Path = ROOT) -> str:
    """The page as the wiki shows it: page links to slugs, other repository paths pinned to `ref`."""
    lines = text.split("\n")
    base = base_url.rstrip("/")

    def one(m: re.Match) -> str:
        bang, label, raw, title = m.groups()
        dest = raw.strip("<>")
        if not dest or dest.startswith(("#", "//")) or SCHEME.match(dest):
            return m.group(0)
        path, sep, frag = dest.partition("#")
        slug = _page_target(dest, known)
        if slug is not None:
            new = slug + (sep + frag if sep else "")
        else:
            target = posixpath.normpath(path.lstrip("/") if path.startswith("/") else posixpath.join(WIKI, path))
            if target.startswith("../") or target == "..":
                raise ValueError(f"{page}.md links {dest}, outside the repository")
            kind = "raw" if bang else ("tree" if path.endswith("/") or (root / target).is_dir() else "blob")
            new = f"{base}/-/{kind}/{urllib.parse.quote(ref)}/{target}" + (sep + frag if sep else "")
        return f"{bang}[{label}]({new}{title})"

    for i, line in _outside_fences(text):
        # Odd-numbered parts are inline code spans: kept as they are.
        parts = re.split(r"(`[^`]*`)", line)
        lines[i] = "".join(p if k % 2 else LINK.sub(one, p) for k, p in enumerate(parts))
    return "\n".join(lines)


def build(out: Path, ref: str, base_url: str, root: Path = ROOT) -> list[str]:
    """Write the published pages into `out` (emptied first, its .git kept). Returns the file names."""
    known = pages(root)
    out.mkdir(parents=True, exist_ok=True)
    for child in out.iterdir():
        if child.name == ".git":
            continue
        shutil.rmtree(child) if child.is_dir() else child.unlink()
    written = []
    for slug, path in known.items():
        text = rewrite(path.read_text(encoding="utf-8"), slug, known, base_url, ref, root)
        (out / f"{slug}.md").write_text(text, encoding="utf-8", newline="\n")
        written.append(f"{slug}.md")
    return written


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    ap.add_argument("--release", action="store_true", help="also refuse drafts and stubs")
    sub = ap.add_subparsers(dest="cmd")
    b = sub.add_parser("build", help="write the pages as the wiki shows them")
    b.add_argument("--ref", required=True, help="the release tag the repository links point at")
    b.add_argument("--base-url", required=True, help="the project URL, such as https://gitlab.com/johanproust/footnote")
    b.add_argument("--out", required=True, type=Path)
    args = ap.parse_args(argv)

    found = problems(release=args.release or args.cmd == "build")
    if found:
        print("wiki: " + "\n      ".join(found), file=sys.stderr)
        return 1
    if args.cmd == "build":
        written = build(args.out, args.ref, args.base_url)
        print(f"wiki: {len(written)} pages for {args.ref} in {args.out}")
    else:
        print(f"wiki: {len(pages())} pages pass" + (" the release rules" if args.release else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
