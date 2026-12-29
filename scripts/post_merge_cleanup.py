#!/usr/bin/env python3
"""Clean up after a merged branch: worktree (with its build output), local and remote branch, then fast-forward main.

Usage: python scripts/post_merge_cleanup.py <branch> [--worktree <path>] [--apply]
Dry run by default. Refuses when the GitLab MR is not merged or the worktree has uncommitted changes.
It stops no process: close a dev server running from the worktree first (git cannot remove a locked folder).
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
from gitlab_api import GitLab, detect_project, project_ref  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


def git(cwd: Path | str, *args: str) -> tuple[int, str]:
    p = _common.git(*args, cwd=cwd)
    return p.returncode, (p.stdout if p.returncode == 0 else p.stderr or p.stdout).strip()


def merged_mr_shas(gl: GitLab, project: str, branch: str) -> list[str] | None:
    """Return head SHAs of merged MRs for ``branch``, or None if no merged MR exists."""
    mrs = gl.paginate(f"/projects/{project_ref(project)}/merge_requests", {"source_branch": branch, "state": "merged"})
    matched = [mr for mr in mrs if mr.get("source_branch") == branch]
    if not matched:
        return None
    return [sha for mr in matched for sha in (mr.get("sha"), mr.get("merge_commit_sha"), mr.get("squash_commit_sha")) if sha]


def mr_merged(gl: GitLab, project: str, branch: str) -> bool:
    return merged_mr_shas(gl, project, branch) is not None


def is_commit_merged(cwd: Path, commit_sha: str, mr_shas: list[str]) -> bool:
    """True when ``commit_sha`` is an ancestor of main/origin/main or a merged MR's SHA."""
    if not commit_sha:
        return False
    for target in ("origin/main", "main"):
        if git(cwd, "rev-parse", "--verify", "--quiet", target)[0] == 0:
            if git(cwd, "merge-base", "--is-ancestor", commit_sha, target)[0] == 0:
                return True
    for sha in mr_shas:
        if commit_sha == sha or git(cwd, "merge-base", "--is-ancestor", commit_sha, sha)[0] == 0:
            return True
    return False


def find_worktree(cwd: Path, branch: str) -> str | None:
    _, out = git(cwd, "worktree", "list", "--porcelain")
    path = None
    for line in out.splitlines():
        if line.startswith("worktree "):
            path = line[9:]
        elif line == f"branch refs/heads/{branch}":
            return path
    return None


def plan(
    branch: str,
    merged: bool,
    worktree: str | None,
    dirty: bool,
    remote_exists: bool,
    local_exists: bool,
    local_merged: bool = True,
    remote_merged: bool = True,
) -> tuple[list[str], str | None]:
    """Return (steps, refusal). A refusal means no step may run."""
    if branch in ("main", "master"):
        return [], f"refusing to clean up {branch}"
    if not merged:
        return [], f"no merged MR found for {branch}"
    if local_exists and not local_merged:
        return [], f"local branch {branch} has unmerged commits (reused branch name?)"
    if remote_exists and not remote_merged:
        return [], f"remote branch origin/{branch} has unmerged commits"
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
    dirty = False
    if worktree and Path(worktree).exists():
        wt_status_rc, wt_status_out = git(worktree, "status", "--porcelain")
        if wt_status_rc != 0:
            detail = f": {wt_status_out}" if wt_status_out else ""
            print(f"refused: failed to check worktree {worktree} status (exit {wt_status_rc}){detail}", file=sys.stderr)
            return 1
        dirty = bool(wt_status_out)
    local_rc, local_sha = git(ROOT, "rev-parse", "--verify", "--quiet", f"refs/heads/{a.branch}")
    local_exists = local_rc == 0
    remote_ref = f"refs/heads/{a.branch}"
    remote_rc, remote_out = git(ROOT, "ls-remote", "--heads", "origin", "--", remote_ref)
    if remote_rc != 0:
        print(f"refused: failed to query remote origin for {a.branch}: {remote_out}", file=sys.stderr)
        return 1
    remote_sha = ""
    for line in remote_out.splitlines():
        parts = line.split(None, 1)
        if len(parts) == 2 and parts[1] == remote_ref:
            remote_sha = parts[0]
            break
    remote_exists = bool(remote_sha)
    mr_shas = merged_mr_shas(GitLab(), detect_project(None), a.branch)
    merged = mr_shas is not None
    local_merged = (not local_exists) or (merged and is_commit_merged(ROOT, local_sha, mr_shas or []))
    remote_merged = (not remote_exists) or (merged and is_commit_merged(ROOT, remote_sha, mr_shas or []))

    steps, refusal = plan(
        a.branch,
        merged,
        worktree,
        dirty,
        remote_exists,
        local_exists,
        local_merged=local_merged,
        remote_merged=remote_merged,
    )
    if refusal:
        print(f"refused: {refusal}", file=sys.stderr)
        return 1
    print(("Applying:" if a.apply else "Dry run, would:") + "".join(f"\n  - {s}" for s in steps))
    if not a.apply:
        return 0

    cmds = []
    if worktree:
        cmds.append(("worktree", ["worktree", "remove", "--force", "--", worktree]))  # clean checked above; --force drops ignored build output
    if local_exists:
        cmds.append(("local branch", ["branch", "-D", "--", a.branch]))
    if remote_exists:
        cmds.append(
            ("remote branch", ["push", f"--force-with-lease={remote_ref}:{remote_sha}", "origin", f":{remote_ref}"])
        )
    cmds += [("prune", ["fetch", "--prune", "origin"]), ("worktree prune", ["worktree", "prune"])]
    for label, args in cmds:
        code, out = git(ROOT, *args)
        if label == "remote branch" and code and ("remote ref does not exist" in out or "(stale info)" in out):
            check_code, check_out = git(ROOT, "ls-remote", "--heads", "origin", "--", remote_ref)
            if check_code == 0 and not check_out:
                print("remote branch: ok (already deleted)")
                continue
            if check_code:
                out += f"; remote re-check failed: {check_out}"
        print(f"{label}: {'ok' if code == 0 else 'FAILED ' + out}")
        if code:
            return 1
    on_main = git(ROOT, "branch", "--show-current")[1] == "main"
    status_rc, status_out = git(ROOT, "status", "--porcelain")
    clean = status_rc == 0 and not status_out
    if on_main and clean:
        code, out = git(ROOT, "merge", "--ff-only", "origin/main")
        print(f"fast-forward main: {'ok' if code == 0 else 'FAILED ' + out}")
        return code
    print("fast-forward main: skipped (main checkout is not on a clean main)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
