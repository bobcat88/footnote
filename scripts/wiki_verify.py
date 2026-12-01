"""The published wiki equals the build of a release tag: the wiki:verify job of the release pipeline.

    python scripts/wiki_verify.py DIR --tag vX.Y.Z

DIR is a clone of the GitLab wiki into which `check_wiki.py build --ref vX.Y.Z --out DIR` has just written the pages. The wiki
matches when `git status --porcelain` in DIR is empty: no changed, new or missing page. Otherwise the job fails and the
maintainer runs scripts/publish_wiki.sh (their own SSH key). CI holds no token for the wiki.
"""
import argparse
import subprocess
import sys
from pathlib import Path


def drift(clone: Path) -> list[str]:
    """The paths `git status --porcelain` reports in the wiki clone; empty when the wiki equals the build.

    The build writes LF bytes. A clone checked out under core.autocrlf=true (a Windows machine) keeps stat data that makes
    git report every page as changed, so the clone is re-hashed first (with autocrlf off): only content counts.
    """
    git = ["git", "-C", str(clone), "-c", "core.autocrlf=false"]
    subprocess.run([*git, "add", "-A"], check=True, capture_output=True)
    out = subprocess.run([*git, "status", "--porcelain"], check=True, capture_output=True, text=True).stdout
    return [line for line in out.splitlines() if line]


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    ap.add_argument("clone", type=Path, help="the wiki clone, with the build written into it")
    ap.add_argument("--tag", required=True, help="the release tag the build was made for")
    args = ap.parse_args(argv)

    changed = drift(args.clone)
    if changed:
        print(f"wiki: the published wiki differs from the build for {args.tag}:", file=sys.stderr)
        print("      " + "\n      ".join(changed), file=sys.stderr)
        print(f"wiki: run scripts/publish_wiki.sh {args.tag}, then retry this job", file=sys.stderr)
        return 1
    print(f"wiki: the published wiki matches {args.tag}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
