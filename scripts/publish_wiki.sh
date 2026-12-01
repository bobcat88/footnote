#!/usr/bin/env bash
# Publish docs/wiki/ to the GitLab wiki for a release tag, as the maintainer, with their own git credentials (an SSH key for
# git@gitlab.com). No token: the release pipeline only verifies the wiki (the wiki:verify job of .gitlab-ci.yml, #354).
#
#   scripts/publish_wiki.sh vX.Y.Z             clone the wiki, write its pages for vX.Y.Z, commit, push (never forced)
#   scripts/publish_wiki.sh vX.Y.Z --dry-run   the same up to the commit: print the change, change nothing remote
#
# WIKI_REMOTE overrides the wiki's remote (tests use a local bare repository). Run it on the release commit, before its
# tag is pushed: the pages are built from this checkout's docs/wiki/.
set -euo pipefail

usage() {
  echo "usage: scripts/publish_wiki.sh vX.Y.Z [--dry-run]" >&2
  exit 2
}

[[ $# -ge 1 && $# -le 2 ]] || usage
TAG="$1"
DRY_RUN=0
if [[ $# -eq 2 ]]; then
  [[ "$2" == "--dry-run" ]] || usage
  DRY_RUN=1
fi
[[ "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "publish_wiki: '$TAG' is not a release tag (vX.Y.Z)" >&2; exit 2; }

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WIKI_REMOTE="${WIKI_REMOTE:-git@gitlab.com:johanproust/footnote.wiki.git}"
BASE_URL="https://gitlab.com/johanproust/footnote"

PY=""
for candidate in python3 python; do
  if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c 'import sys' >/dev/null 2>&1; then
    PY="$candidate"
    break
  fi
done
[[ -n "$PY" ]] || { echo "publish_wiki: no working python3 or python" >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
CLONE="$WORK/wiki"

git clone --quiet "$WIKI_REMOTE" "$CLONE" || {
  echo "publish_wiki: cannot clone $WIKI_REMOTE (check your SSH key; a wiki with no page yet needs its home page made in the web UI)" >&2
  exit 1
}
# The pages are published byte for byte as built, whatever line-ending setting the maintainer's git has.
git -C "$CLONE" config core.autocrlf false

"$PY" "$ROOT/scripts/check_wiki.py" build --ref "$TAG" --base-url "$BASE_URL" --out "$CLONE"

cd "$CLONE"
# An empty wiki has no branch yet: start one named main (the wiki's own default branch is kept otherwise).
git rev-parse -q --verify HEAD >/dev/null || git symbolic-ref HEAD refs/heads/main
git add -A
if git diff --cached --quiet; then
  echo "publish_wiki: the wiki already matches $TAG"
  exit 0
fi

if [[ $DRY_RUN -eq 1 ]]; then
  git diff --cached --stat
  git diff --cached
  echo "publish_wiki: dry run for $TAG, nothing committed or pushed"
  exit 0
fi

# Your git identity, as on any commit you make. No force: a wiki that moved on its own makes this push fail.
git commit -q -m "docs(wiki): publish $TAG"
git push origin HEAD
echo "publish_wiki: wiki published for $TAG"
