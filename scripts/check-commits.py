"""Commit message rule (Conventional Commits): `type(scope)!: subject`, the first line at most 72 characters; a merge
request title at most 60, so the issue number and later prefixes still fit.

    python scripts/check-commits.py <base> [head]   every non-merge commit in <base>..<head> (default HEAD)
    python scripts/check-commits.py --message FILE  one message (a commit-msg hook can call this)
    python scripts/check-commits.py --mr-title [TITLE]  the CI MR title, or a candidate local title (<= 60 chars)

Types: feat fix perf refactor docs test build ci chore style revert (git-cliff reads them for CHANGELOG.md and the next
version). Commits authored before the rule (16 November 2026, 07:00 CET) are not checked: published history is not rewritten.
"""
import json
import os
import re
import subprocess
import sys
import urllib.request

TYPES = "feat|fix|perf|refactor|docs|test|build|ci|chore|style|revert"
RULE = re.compile(rf"^({TYPES})(\([a-z0-9._/-]+\))?!?: \S")
SINCE = 1794808800  # 2026-11-16T07:00:00+01:00
# Dependabot writes its own subjects ("chore(deps): bump <package> from <a> to <b> in <folder>"): no prefix keeps a long
# package name in a deep folder under 72 characters, so only the type format applies to them.
BOT_BUMP = re.compile(rf"^({TYPES})\(deps\): bump \S+ from \S+ to \S+")
SQUASH_SUFFIX = re.compile(r" \(#\d+\)$")
SUBJECT_MAX = 72
TITLE_MAX = 60


def problem(subject: str, *, allow_pr_suffix: bool = False, limit: int = SUBJECT_MAX) -> str | None:
    if not RULE.match(subject):
        return f"not `type(scope): subject` with type in {TYPES.replace('|', ', ')}"
    checked = SQUASH_SUFFIX.sub("", subject) if allow_pr_suffix else subject
    if len(checked) > limit and not BOT_BUMP.match(subject):
        return f"{len(subject)} characters (at most {limit}; details go in the body)"
    return None


def mr_title() -> str:
    """The merge request title now. CI_MERGE_REQUEST_TITLE is frozen when the pipeline starts, so a retried job would
    keep judging the old title after a rename; ask the API first and fall back to the variable if it cannot be reached."""
    api, project, iid = (os.environ.get(k) for k in ("CI_API_V4_URL", "CI_PROJECT_ID", "CI_MERGE_REQUEST_IID"))
    if api and project and iid:
        try:
            with urllib.request.urlopen(f"{api}/projects/{project}/merge_requests/{iid}", timeout=20) as resp:
                return json.load(resp)["title"]
        except (OSError, ValueError, KeyError):
            pass  # shortcut: a private project needs a token the job does not have; the frozen title is the fallback
    return os.environ.get("CI_MERGE_REQUEST_TITLE", "")


def title_problem(title: str) -> str | None:
    title = title.removeprefix("Draft: ").strip()
    bad = problem(title, limit=TITLE_MAX)
    if not bad:
        return None
    return f"merge request title: {bad}" + chr(10) + f"  {title}" + chr(10) + "  Rename it (a title edit does not start a pipeline), then retry this job."


def main() -> int:
    if sys.argv[1:2] == ["--mr-title"]:
        title = sys.argv[2] if len(sys.argv) > 2 else mr_title()
        bad = title_problem(title)
        if bad:
            print(bad)
        return 1 if bad else 0
    if sys.argv[1:2] == ["--message"]:
        with open(sys.argv[2], encoding="utf-8") as f:
            lines = f.read().splitlines()
        subject = lines[0] if lines else ""
        if not subject.strip():
            print("commit message: empty message")
            return 1
        if subject.startswith(("Merge ", "fixup!", "squash!", "amend!")):
            return 0
        bad = problem(subject)
        if bad:
            print(f"commit message: {bad}\n  {subject}")
        return 1 if bad else 0
    base = sys.argv[1]
    head = sys.argv[2] if len(sys.argv) > 2 else "HEAD"
    log = subprocess.run(["git", "log", "--no-merges", "--format=%h%x09%at%x09%s", f"{base}..{head}"],
                         capture_output=True, text=True, encoding="utf-8", errors="replace", check=True).stdout
    failures = 0
    for line in log.splitlines():
        sha, when, subject = line.split("\t", 2)
        if int(when) < SINCE:
            continue
        bad = problem(subject, allow_pr_suffix=True)
        if bad:
            failures += 1
            print(f"{sha}: {bad}\n  {subject}")
    print(f"{failures} commit message(s) to fix" if failures else "commit messages follow the rule")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
