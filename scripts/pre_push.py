"""Decide what the pre-push hook must do for each pushed ref (ADR 0002).

Reads git's pre-push lines on stdin: `<local ref> <local sha> <remote ref> <remote sha>`.
When a ref needs it, runs scripts/check.sh on this checkout with FOOTNOTE_GATE_STRICT=1, so a fast run or a mandatory
skipped step fails the push. A tag needs a full gate; a branch needs the mode gate_scope.py picks for its changes.
Exit 0: push. Exit 1: refuse, with the reason on stderr. `git push --no-verify` stays the explicit bypass.
"""
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
import gate_scope  # noqa: E402
import release_local  # noqa: E402
from _common import is_docs_only  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent

ZERO = "0" * 40
RUN_GATE = 10
# git sets these for hooks; inside check.sh they break the rust-analyzer test.
GIT_HOOK_ENV = ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX", "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES")


def git(*args):
    return _common.git(*args, check=True, errors="strict").stdout.strip()


def check_commits(commit_sha: str) -> int:
    script = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-commits.py")
    return subprocess.run([sys.executable, script, "origin/main", commit_sha]).returncode


def passed_trees(required: str) -> set[str]:
    return _common.stamped_trees(Path(git("rev-parse", "--git-common-dir")), required)


def required_mode(base: str, commit: str, changed: list[str], is_tag: bool) -> str:
    """The gate mode a stamp must cover for this ref."""
    if is_tag:
        return "full"
    diffs = {}
    for path in changed:
        if path in gate_scope.RELEASE_PREP_MANIFESTS:
            diffs[path] = gate_scope.manifest_diff_lines(Path.cwd(), base, commit, path=path) or []
    return str(gate_scope.classify(changed, manifest_diffs=diffs)["mode"])


def check_hygiene() -> bool:
    """Run the repo hygiene check (relative doc links, banned dated logs). Fast, no network."""
    script = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check_repo_hygiene.py")
    return subprocess.run([sys.executable, script, "--strict"], cwd=ROOT).returncode == 0


def decide(sha, *, changed, behind_main, tree, passed, head, dirty, skip_requested, is_tag=False, hygiene_ok=None):
    """Return (code, message) for one pushed commit. `passed` holds the trees stamped for the mode this ref needs.

    `hygiene_ok` is the result of check_repo_hygiene.py for a docs-only push (None: not run)."""
    if is_docs_only(changed) and not is_tag:
        if sha != head:
            return 1, f"{sha[:10]} is not the checked-out commit, so the hygiene check cannot test it. Check it out and push from there."
        if dirty:
            return 1, "The worktree has uncommitted or untracked files, so the hygiene check would test something else. Commit or stash them."
        if hygiene_ok is False:
            return 1, (f"{sha[:10]} is docs-only but python scripts/check_repo_hygiene.py --strict fails "
                       "(broken doc link or banned file). Fix it, then push.")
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


def main(gate_modes: set[str] | None = None):
    """Decide every pushed ref. Return 0, 1 or RUN_GATE; `gate_modes` collects the modes that need a run."""
    git("fetch", "-q", "origin", "main")
    head = git("rev-parse", "HEAD")
    dirty = bool(git("status", "--porcelain"))
    skip = os.environ.get("FOOTNOTE_SKIP_CHECK", "").strip().lower() not in ("", "0", "false", "no")
    worst = 0
    for line in sys.stdin:
        parts = line.split()
        if len(parts) != 4 or parts[1] == ZERO:
            continue
        sha = parts[1]
        is_tag = parts[2].startswith("refs/tags/")
        commit = git("rev-parse", f"{sha}^{{commit}}")
        base = git("merge-base", "origin/main", commit)
        changed = [p for p in git("diff", "--name-only", "--no-renames", "-z", base, commit).split("\0") if p]
        behind = subprocess.run(["git", "merge-base", "--is-ancestor", "origin/main", commit]).returncode != 0
        required = required_mode(base, commit, changed, is_tag)
        hygiene = check_hygiene() if is_docs_only(changed) and not is_tag else None
        code, msg = decide(commit, changed=changed, behind_main=behind, tree=git("rev-parse", f"{commit}^{{tree}}"),
                           passed=passed_trees(required), head=head, dirty=dirty, skip_requested=skip, is_tag=is_tag,
                           hygiene_ok=hygiene)
        if msg:
            print(f"pre-push: {msg}", file=sys.stderr)
        if code == 1:
            return 1
        if code == 0 and check_commits(commit) != 0:
            return 1
        if code == RUN_GATE and gate_modes is not None:
            gate_modes.add(required)
        worst = max(worst, code)
    return worst


def run_gate(full: bool) -> int:
    env = {k: v for k, v in os.environ.items() if k not in GIT_HOOK_ENV}
    env["FOOTNOTE_GATE_STRICT"] = "1"
    # Git Bash by path: on Windows a bare "bash" can start WSL.
    cmd = [release_local.find_git_bash(), "scripts/check.sh", *(["--full"] if full else [])]
    toplevel = git("rev-parse", "--show-toplevel") or str(ROOT)
    return subprocess.run(cmd, cwd=toplevel, env=env, stdin=subprocess.DEVNULL).returncode


def run() -> int:
    gate_modes: set[str] = set()
    code = main(gate_modes)
    if code != RUN_GATE:
        return code
    return 0 if run_gate("full" in gate_modes) == 0 else 1


if __name__ == "__main__":
    sys.exit(run())
