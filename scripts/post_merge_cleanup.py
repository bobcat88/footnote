#!/usr/bin/env python3
"""Clean up after a merged branch: worktree (with its build output), local and remote branch, then fast-forward main.

Usage: python scripts/post_merge_cleanup.py <branch> [--worktree <path>] [--apply]
Dry run by default. Refuses when the GitLab MR is not merged or the worktree has uncommitted changes.
It stops no process: close a dev server running from the worktree first (git cannot remove a locked folder).
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gitlab_api import GitLab, detect_project, project_ref  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


def git(cwd: Path | str, *args: str) -> tuple[int, str]:
    p = subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, encoding="utf-8", errors="replace")
    return p.returncode, (p.stdout if p.returncode == 0 else p.stderr or p.stdout).strip()


def mr_merged(gl: GitLab, project: str, branch: str) -> bool:
    mrs = gl.paginate(f"/projects/{project_ref(project)}/merge_requests", {"source_branch": branch, "state": "merged"})
    return any(mr.get("source_branch") == branch for mr in mrs)


def find_worktree(cwd: Path, branch: str) -> str | None:
    _, out = git(cwd, "worktree", "list", "--porcelain")
    path = None
    for line in out.splitlines():
        if line.startswith("worktree "):
            path = line[9:]
        elif line == f"branch refs/heads/{branch}":
            return path
    return None


def plan(branch: str, merged: bool, worktree: str | None, dirty: bool, remote_exists: bool, local_exists: bool) -> tuple[list[str], str | None]:
    """Return (steps, refusal). A refusal means no step may run."""
    if branch in ("main", "master"):
        return [], f"refusing to clean up {branch}"
    if not merged:
        return [], f"no merged MR found for {branch}"
    if worktree and dirty:
        return [], f"worktree {worktree} has uncommitted changes"
    steps = []
    if worktree:
        steps.append(f"remove worktree {worktree} (build output and node_modules go with it)")
    if local_exists:
        steps.append(f"delete local branch {branch}")
    if remote_exists:
        steps.append(f"delete remote branch origin/{branch}")
    steps += ["prune remote refs and worktree records", "fast-forward main"]
    return steps, None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("branch")
    ap.add_argument("--worktree", help="worktree path (default: the one that has the branch checked out)")
    ap.add_argument("--apply", action="store_true", help="act; without it only list the steps")
    a = ap.parse_args()

    worktree = a.worktree or find_worktree(ROOT, a.branch)
    dirty = bool(worktree and Path(worktree).exists() and git(worktree, "status", "--porcelain")[1])
    local_exists = git(ROOT, "rev-parse", "--verify", "--quiet", f"refs/heads/{a.branch}")[0] == 0
    remote_exists = bool(git(ROOT, "ls-remote", "--heads", "origin", a.branch)[1])
    merged = mr_merged(GitLab(), detect_project(None), a.branch)

    steps, refusal = plan(a.branch, merged, worktree, dirty, remote_exists, local_exists)
    if refusal:
        print(f"refused: {refusal}", file=sys.stderr)
        return 1
    print(("Applying:" if a.apply else "Dry run, would:") + "".join(f"\n  - {s}" for s in steps))
    if not a.apply:
        return 0

    cmds = []
    if worktree:
        cmds.append(("worktree", ["worktree", "remove", "--force", worktree]))  # clean checked above; --force drops ignored build output
    if local_exists:
        cmds.append(("local branch", ["branch", "-D", a.branch]))
    if remote_exists:
        cmds.append(("remote branch", ["push", "origin", "--delete", a.branch]))
    cmds += [("prune", ["fetch", "--prune", "origin"]), ("worktree prune", ["worktree", "prune"])]
    for label, args in cmds:
        code, out = git(ROOT, *args)
        print(f"{label}: {'ok' if code == 0 else 'FAILED ' + out}")
        if code:
            return 1
    on_main = git(ROOT, "branch", "--show-current")[1] == "main"
    clean = not git(ROOT, "status", "--porcelain")[1]
    if on_main and clean:
        code, out = git(ROOT, "merge", "--ff-only", "origin/main")
        print(f"fast-forward main: {'ok' if code == 0 else 'FAILED ' + out}")
        return code
    print("fast-forward main: skipped (main checkout is not on a clean main)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
