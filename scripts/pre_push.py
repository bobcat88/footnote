"""Decide what the pre-push hook must do for each pushed ref (ADR 0002).

Reads git's pre-push lines on stdin: `<local ref> <local sha> <remote ref> <remote sha>`.
Exit 0: every ref is safe to push without a run. Exit 10: run scripts/check.sh on this checkout.
Exit 1: refuse, with the reason on stderr. `git push --no-verify` stays the explicit bypass.
"""
import os
import subprocess
import sys

ZERO = "0" * 40
RUN_GATE = 10
STAMP = "footnote-gate-passed"


def git(*args):
    return subprocess.run(
        ["git", *args], capture_output=True, text=True, encoding="utf-8", check=True
    ).stdout.strip()


def check_commits(commit_sha: str) -> int:
    script = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-commits.py")
    return subprocess.run([sys.executable, script, "origin/main", commit_sha]).returncode


def is_docs_only(paths):
    """Top-level Markdown and docs/ are never compiled. rules/ and skills/ Markdown is (include_str!)."""
    return bool(paths) and all(p.startswith("docs/") or ("/" not in p and p.endswith(".md")) for p in paths)


def passed_trees():
    try:
        with open(os.path.join(git("rev-parse", "--git-common-dir"), STAMP), encoding="utf-8") as f:
            return {line.strip() for line in f if line.strip()}
    except OSError:
        return set()


def decide(sha, *, changed, behind_main, tree, passed, head, dirty, skip_requested):
    """Return (code, message) for one pushed commit."""
    if is_docs_only(changed):
        return 0, None
    if behind_main:
        return 1, f"{sha[:10]} does not contain origin/main. Merge or rebase onto origin/main, then push."
    if tree in passed:
        return 0, None
    if skip_requested:
        return 1, (f"FOOTNOTE_SKIP_CHECK is for docs-only pushes, and {sha[:10]} changes code. "
                   "Run bash scripts/check.sh, or bypass on purpose with git push --no-verify.")
    if sha != head:
        return 1, f"{sha[:10]} is not the checked-out commit, so the gate cannot test it. Check it out and push from there."
    if dirty:
        return 1, "The worktree has uncommitted or untracked files, so the gate would test something else. Commit or stash them."
    return RUN_GATE, None


def main():
    git("fetch", "-q", "origin", "main")
    head = git("rev-parse", "HEAD")
    dirty = bool(git("status", "--porcelain"))
    passed = passed_trees()
    skip = os.environ.get("FOOTNOTE_SKIP_CHECK", "").strip().lower() not in ("", "0", "false", "no")
    worst = 0
    for line in sys.stdin:
        parts = line.split()
        if len(parts) != 4 or parts[1] == ZERO:
            continue
        sha = parts[1]
        commit = git("rev-parse", f"{sha}^{{commit}}")
        base = git("merge-base", "origin/main", commit)
        changed = [p for p in git("diff", "--name-only", "--no-renames", "-z", base, commit).split("\0") if p]
        behind = subprocess.run(["git", "merge-base", "--is-ancestor", "origin/main", commit]).returncode != 0
        code, msg = decide(commit, changed=changed, behind_main=behind, tree=git("rev-parse", f"{commit}^{{tree}}"),
                           passed=passed, head=head, dirty=dirty, skip_requested=skip)
        if msg:
            print(f"pre-push: {msg}", file=sys.stderr)
        if code == 1:
            return 1
        if code == 0 and check_commits(commit) != 0:
            return 1
        worst = max(worst, code)
    return worst


if __name__ == "__main__":
    sys.exit(main())
