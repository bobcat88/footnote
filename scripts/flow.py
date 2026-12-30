#!/usr/bin/env python3
"""Checkpointed end-to-end workflow CLI for Footnote.

Subcommands:
  check    Run scripts/check.sh with --fast, --scoped, or --full.
  mr       Validate MR title/hygiene, render UTF-8 body from template, and open/update GitLab MR.
  land     Validate open disjoint MRs, run one combined full gate in an integration worktree,
           squash-merge while origin/main still holds what was tested, clean up, and reinstall locally
           when engine/launcher changed.
  release  Checkpointed resumable release flow: preflight -> bump_and_changelog -> release_mr ->
           tag -> build_sign_publish -> verify_live.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import shutil
import subprocess
import sys
import tomllib
import urllib.error
import urllib.request
from pathlib import Path
from typing import Callable, Mapping, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
import gitlab_api  # noqa: E402
import release_local  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


def default_worktree_base(os_name: str = os.name, home: Path | None = None) -> Path:
    """Parent of the worktrees flow creates; on Unix a per-user folder, never the shared /tmp."""
    if os_name == "nt":
        return Path(r"D:\wt")
    return (Path.home() if home is None else home) / ".cache" / "footnote-flow"


PRIVATE_WORKTREE_BASE = Path.home() / ".cache" / "footnote-flow"
RELEASE_WORKTREE_DIR = default_worktree_base()
DEFAULT_GATE_WORKTREE = RELEASE_WORKTREE_DIR / "fn-gate"
DEFAULT_SIGNATURE = (
    '<img src="https://gitlab.com/johanproust/footnote/-/raw/main/docs/assets/agents/gemini.svg" '
    'width="16" height="16" align="absmiddle" alt="Gemini" /> **Antigravity · Gemini 4 Neon**'
)
CI_GUARD = ' && $RUN_GITLAB_RELEASE == "1"'
# Every lockfile read by scripts/third_party.py; MR hygiene checks notices when any of these change.
NOTICE_LOCKFILES = (
    "Cargo.lock",
    "crates/gguf-runtime/Cargo.lock",
    "crates/lang-cpp/Cargo.lock",
    "apps/launcher/src-tauri/Cargo.lock",
    "apps/launcher/package-lock.json",
)
# check.sh fails instead of passing when a mandatory step was skipped.
STRICT_GATE = {"FOOTNOTE_GATE_STRICT": "1"}
RELEASE_STEPS = (
    "preflight",
    "bump_and_changelog",
    "release_mr",
    "tag",
    "build_sign_publish",
    "verify_live",
)
INSTALL_TRIGGER_PREFIXES = ("src/", "crates/", "apps/launcher/")
INSTALL_TRIGGER_EXACT = frozenset({"Cargo.toml", "Cargo.lock"})


class FlowError(Exception):
    """Actionable failure in flow.py."""


def _run(
    cmd: Sequence[str],
    *,
    cwd: Path = ROOT,
    env: Mapping[str, str] | None = None,
    capture: bool = False,
    check: bool = True,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> subprocess.CompletedProcess[str]:
    return _common.run_cmd(
        cmd, error_cls=FlowError, cwd=cwd, env=env, capture=capture, check=check, runner=runner,
        errors="replace", include_stdout_on_error=True,
    )


def ensure_private_dir(path: Path) -> None:
    """Create `path` for the current user only; refuse a symlink or another user's folder."""
    if path.is_symlink():
        raise FlowError(f"refusing symlinked worktree folder: {path}")
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    if hasattr(os, "getuid"):
        if path.lstat().st_uid != os.getuid():
            raise FlowError(f"worktree folder {path} belongs to another user")
        path.chmod(0o700)


def prepare_worktree_path(
    wt: Path,
    *,
    root: Path,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> bool:
    """Return True if `wt` is an existing worktree of this repository, False if it is free to create."""
    if wt.parent == PRIVATE_WORKTREE_BASE:
        ensure_private_dir(wt.parent)
    if wt.is_symlink():
        raise FlowError(f"refusing symlinked worktree: {wt}")
    if not wt.exists():
        return False
    listing = _run(["git", "worktree", "list", "--porcelain"], cwd=root, capture=True, runner=runner).stdout
    registered = {
        os.path.normcase(os.path.realpath(line.removeprefix("worktree ")))
        for line in listing.splitlines()
        if line.startswith("worktree ")
    }
    if os.path.normcase(os.path.realpath(wt)) not in registered:
        raise FlowError(f"{wt} exists but is not a worktree of this repository; move it away and retry")
    return True


def git_common_dir(root: Path = ROOT, runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run) -> Path:
    """Resolve the repository's shared .git directory for checkpoint storage."""
    proc = _run(["git", "rev-parse", "--git-common-dir"], cwd=root, capture=True, runner=runner)
    p = Path(proc.stdout.strip())
    return p if p.is_absolute() else (root / p).resolve()


def checkpoint_path(name: str, *, common_dir: Path | None = None, root: Path = ROOT) -> Path:
    base = common_dir if common_dir is not None else git_common_dir(root)
    safe = re.sub(r"[^A-Za-z0-9._-]", "-", name)
    return base / "footnote-flow" / f"{safe}.json"


def load_checkpoint(path: Path) -> dict[str, object]:
    if not path.is_file():
        return {"completed": []}
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        raise FlowError(f"failed to read checkpoint {path}: {err}") from err
    if not isinstance(data, dict) or not isinstance(data.get("completed"), list):
        raise FlowError(f"invalid checkpoint format in {path}")
    return data


def save_checkpoint(path: Path, state: dict[str, object]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    state["updated_at"] = dt.datetime.now(dt.timezone.utc).isoformat()
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8", newline="\n")
    tmp.replace(path)


def check_ci_backup_parity(root: Path = ROOT) -> None:
    ci_path = root / ".gitlab-ci.yml"
    backup_path = root / "docs" / "gitlab-ci.hosted-backup.yml"
    if not ci_path.is_file() or not backup_path.is_file():
        raise FlowError("missing .gitlab-ci.yml or docs/gitlab-ci.hosted-backup.yml")
    ci_text = ci_path.read_text(encoding="utf-8")
    backup_text = backup_path.read_text(encoding="utf-8")
    if CI_GUARD not in ci_text or ci_text.replace(CI_GUARD, "", 1) != backup_text:
        raise FlowError(".gitlab-ci.yml and docs/gitlab-ci.hosted-backup.yml differ beyond the RUN_GITLAB_RELEASE guard")


def render_mr_body(
    root: Path,
    *,
    why: str,
    changes: Sequence[str],
    verification: str,
    not_verified: str,
    gain: str,
    issue: int,
    changelog_updated: bool,
    signature: str = DEFAULT_SIGNATURE,
) -> str:
    """Render a UTF-8 MR description following .gitlab/merge_request_templates/Default.md."""
    change_lines = "\n".join(f"- {item}" for item in changes) if changes else "-"
    cb = "x" if changelog_updated else " "
    return (
        "## Why\n"
        f"{why.strip()}\n\n"
        "## What changed\n"
        f"{change_lines}\n\n"
        "## Verification\n"
        "```text\n"
        f"{verification.strip()}\n"
        "```\n\n"
        "## Not verified and risks\n"
        f"{not_verified.strip()}\n\n"
        f"**User gain:** {gain.strip()}\n\n"
        f"- [{cb}] `CHANGELOG.md` updated, or the change is invisible to users\n\n"
        f"Closes #{issue}\n\n"
        "---\n"
        f"{signature.strip()}\n"
    )


def changed_files_against(
    root: Path,
    base: str,
    head: str = "HEAD",
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> list[str]:
    mb = _run(["git", "merge-base", base, head], cwd=root, capture=True, runner=runner).stdout.strip()
    diff = _run(["git", "diff", "--name-only", "--no-renames", mb, head], cwd=root, capture=True, runner=runner)
    return sorted({line.strip().replace("\\", "/") for line in diff.stdout.splitlines() if line.strip()})


def validate_mr_hygiene(
    root: Path,
    *,
    title: str,
    changed: Sequence[str],
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> list[str]:
    """Validate MR title length, lockfile notices, CI backup parity, and warn on CHANGELOG."""
    warnings: list[str] = []
    _run([sys.executable, str(root / "scripts" / "check-commits.py"), "--mr-title", title], cwd=root, runner=runner)
    if any(p in NOTICE_LOCKFILES for p in changed):
        _run([sys.executable, str(root / "scripts" / "third_party.py"), "--check"], cwd=root, runner=runner)
    if ".gitlab-ci.yml" in changed or "docs/gitlab-ci.hosted-backup.yml" in changed:
        check_ci_backup_parity(root)
    if "CHANGELOG.md" not in changed:
        warnings.append("CHANGELOG.md was not modified (confirm change is invisible to users)")
    return warnings


def find_disjoint_conflicts(mr_files: Mapping[int, Sequence[str]]) -> list[tuple[str, list[int]]]:
    """Return sorted (path, [mr_iids]) entries for paths modified by more than one MR."""
    owners: dict[str, list[int]] = {}
    for iid, paths in sorted(mr_files.items()):
        for p in sorted(set(paths)):
            owners.setdefault(p, []).append(iid)
    return sorted((path, iids) for path, iids in owners.items() if len(iids) > 1)


def needs_local_install(paths: Sequence[str]) -> bool:
    return any(p in INSTALL_TRIGGER_EXACT or p.startswith(INSTALL_TRIGGER_PREFIXES) for p in paths)


def head_url_ok(url: str, timeout: float = 20.0) -> bool:
    """Return True if HTTPS HEAD returns 2xx/3xx."""
    req = urllib.request.Request(url, method="HEAD", headers={"User-Agent": "footnote-flow"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return 200 <= resp.status < 400
    except (urllib.error.URLError, OSError):
        return False


def cmd_check(args: argparse.Namespace) -> int:
    bash = release_local.find_git_bash()
    flag = ["--full"] if args.full else (["--fast"] if args.fast else (["--scoped"] if args.scoped else []))
    _run([bash, "scripts/check.sh", *flag], cwd=ROOT)
    return 0


def cmd_mr(
    args: argparse.Namespace,
    *,
    root: Path = ROOT,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> int:
    changed = changed_files_against(root, args.base, args.branch, runner=runner)
    warnings = validate_mr_hygiene(root, title=args.title, changed=changed, runner=runner)
    for w in warnings:
        print(f"warning: {w}", file=sys.stderr)

    verification = args.verification
    if args.verification_file:
        verification = Path(args.verification_file).read_text(encoding="utf-8")
    body = render_mr_body(
        root,
        why=args.why,
        changes=args.change or [f"Updated {len(changed)} file(s) on `{args.branch}`"],
        verification=verification,
        not_verified=args.not_verified,
        gain=args.gain,
        issue=args.issue,
        changelog_updated=("CHANGELOG.md" in changed),
        signature=args.signature,
    )

    if args.dry_run:
        print(f"[dry-run] glab mr create --source-branch {args.branch} --title {args.title!r}")
        print(body)
        return 0

    cmd = [
        "glab",
        "mr",
        "create",
        "--source-branch",
        args.branch,
        "--target-branch",
        "main",
        "--title",
        args.title,
        "--description",
        body,
        "--yes",
    ]
    if args.draft:
        cmd.append("--draft")
    _run(cmd, cwd=root, runner=runner)
    return 0


def _fetch_mr_meta(
    gl: gitlab_api.GitLab,
    project: str,
    iid: int,
) -> tuple[dict[str, object], list[str]]:
    pref = gitlab_api.project_ref(project)
    mr = gl.request("GET", f"/projects/{pref}/merge_requests/{iid}")
    if not isinstance(mr, dict):
        raise FlowError(f"unexpected MR payload for !{iid}")
    if mr.get("state") != "opened":
        raise FlowError(f"MR !{iid} is not open (state={mr.get('state')!r})")
    if mr.get("draft") or mr.get("work_in_progress"):
        raise FlowError(f"MR !{iid} is a draft; mark it ready first")
    if mr.get("target_branch") != "main":
        raise FlowError(f"MR !{iid} targets {mr.get('target_branch')!r}, not 'main'")
    changes_obj = gl.request("GET", f"/projects/{pref}/merge_requests/{iid}/changes")
    if not isinstance(changes_obj, dict) or changes_obj.get("overflow") or not isinstance(changes_obj.get("changes"), list):
        raise FlowError(f"MR !{iid} changes are incomplete")
    changes_list = changes_obj.get("changes", []) if isinstance(changes_obj, dict) else []
    paths = sorted(
        {
            str(c.get("new_path") or c.get("old_path") or "").replace("\\", "/")
            for c in changes_list
            if isinstance(c, dict) and (c.get("new_path") or c.get("old_path"))
        }
    )
    return mr, paths


def cmd_land(
    args: argparse.Namespace,
    *,
    root: Path = ROOT,
    gl: gitlab_api.GitLab | None = None,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> int:
    project = gitlab_api.detect_project(args.project)
    client = gl if gl is not None else gitlab_api.GitLab()
    mrs: dict[int, dict[str, object]] = {}
    mr_files: dict[int, list[str]] = {}
    for iid in args.mrs:
        mr, paths = _fetch_mr_meta(client, project, iid)
        mrs[iid] = mr
        mr_files[iid] = paths

    conflicts = find_disjoint_conflicts(mr_files)
    if conflicts:
        detail = "; ".join(f"{path}: {', '.join(f'!{i}' for i in iids)}" for path, iids in conflicts)
        raise FlowError(f"MRs are not file-disjoint: {detail}")

    all_paths = sorted({p for paths in mr_files.values() for p in paths})
    will_install = needs_local_install(all_paths)
    install_flags = ["--launcher"] if any(p.startswith("apps/launcher/") for p in all_paths) else []
    if not args.apply:
        print("Dry run, would:")
        print(f"  - combine {len(args.mrs)} disjoint MRs onto origin/main in {args.worktree}")
        print("  - run one `bash scripts/check.sh --full` wave gate")
        for iid in args.mrs:
            print(f"  - squash-merge !{iid} ({mrs[iid].get('source_branch')}) and run post_merge_cleanup.py")
        if will_install:
            command = " ".join(["python scripts/install_local.py", *install_flags])
            print(f"  - run {command} (engine/launcher changed)")
        return 0

    _run(["git", "fetch", "--prune", "origin", "main"], cwd=root, runner=runner)
    wt = Path(args.worktree)
    if not prepare_worktree_path(wt, root=root, runner=runner):
        wt.parent.mkdir(parents=True, exist_ok=True)
        _run(["git", "worktree", "add", "--detach", str(wt), "origin/main"], cwd=root, runner=runner)
    else:
        dirty = _run(["git", "status", "--porcelain"], cwd=wt, capture=True, runner=runner).stdout.strip()
        if dirty:
            raise FlowError(f"integration worktree {wt} has uncommitted changes")
        _run(["git", "checkout", "--detach", "origin/main"], cwd=wt, runner=runner)

    def tree_of(ref: str, cwd: Path) -> str:
        return _run(["git", "rev-parse", f"{ref}^{{tree}}"], cwd=cwd, capture=True, runner=runner).stdout.strip()

    # trees[k] is what origin/main must hold after k squash merges: the MRs are file-disjoint.
    trees = [tree_of("HEAD", wt)]
    for iid in args.mrs:
        branch = str(mrs[iid]["source_branch"])
        _run(["git", "fetch", "origin", branch], cwd=wt, runner=runner)
        _run(["git", "merge", "--no-ff", "--no-edit", str(mrs[iid]["sha"])], cwd=wt, runner=runner)
        trees.append(tree_of("HEAD", wt))

    bash = release_local.find_git_bash()
    _run([bash, "scripts/check.sh", "--full"], cwd=wt, env=STRICT_GATE, runner=runner)

    pref = gitlab_api.project_ref(project)
    for done, iid in enumerate(args.mrs):
        _run(["git", "fetch", "origin", "main"], cwd=root, runner=runner)
        if tree_of("origin/main", root) != trees[done]:
            raise FlowError(f"origin/main moved since the gate ran; !{iid} is not merged. Run land again.")
        client.request(
            "PUT",
            f"/projects/{pref}/merge_requests/{iid}/merge",
            {"squash": True, "should_remove_source_branch": True, "sha": mrs[iid]["sha"]},
        )
        branch = str(mrs[iid]["source_branch"])
        _run([sys.executable, str(root / "scripts" / "post_merge_cleanup.py"), branch, "--apply"], cwd=root, runner=runner)

    if will_install:
        _run([sys.executable, str(root / "scripts" / "install_local.py"), *install_flags], cwd=root, runner=runner)
    return 0


def cmd_release(
    args: argparse.Namespace,
    *,
    root: Path = ROOT,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    head_fn: Callable[[str], bool] = head_url_ok,
    which_fn: Callable[[str], str | None] = shutil.which,
) -> int:
    version = release_local.normalize_version(args.version) if args.version else release_local.workspace_version(root)
    tag = f"v{version}"
    branch = f"release/{tag}"
    wt = RELEASE_WORKTREE_DIR / f"fn-release-{version}"
    cp = checkpoint_path(f"release-{version}", root=root)
    state = load_checkpoint(cp) if args.resume else {"version": version, "completed": []}
    completed: list[str] = list(state.get("completed", []))  # type: ignore[arg-type]

    if args.dry_run:
        print(f"flow release {tag} (dry-run; checkpoint: {cp})")
        for step in RELEASE_STEPS:
            mark = "skip (done)" if step in completed else "run"
            print(f"  - [{mark}] {step}")
        return 0

    def run_step(name: str, fn: Callable[[], None]) -> None:
        if name in completed:
            print(f"flow release {tag}: skipping completed step '{name}'")
            return
        print(f"flow release {tag}: running step '{name}'")
        fn()
        completed.append(name)
        state["completed"] = completed
        save_checkpoint(cp, state)

    def do_preflight() -> None:
        release_local.validate_preconditions(root, args.key_file, dry_run=False, runner=runner)
        _run([sys.executable, str(root / "scripts" / "third_party.py"), "--check"], cwd=root, runner=runner)
        # Before the tag exists: a missing tool or unpinned DLL found later would leave a tag without a release.
        tools = [sys.executable, str(root / "scripts" / "release_local.py"), "--check-tools", *release_flags()]
        _run(tools, cwd=root, runner=runner)

    def release_flags() -> list[str]:
        flags = []
        if args.allow_missing_plugins:
            flags.append("--allow-missing-plugins")
        if args.no_linux:
            flags.append("--no-linux")
        return flags

    def do_bump() -> None:
        _run(["git", "fetch", "origin", "main"], cwd=root, runner=runner)
        if not prepare_worktree_path(wt, root=root, runner=runner):
            wt.parent.mkdir(parents=True, exist_ok=True)
            _run(["git", "worktree", "add", str(wt), "-b", branch, "origin/main"], cwd=root, runner=runner)
        _run([sys.executable, str(wt / "scripts" / "next-version.py"), "--set", version, "--sync-prices"], cwd=wt, runner=runner)
        cliff = which_fn("git-cliff") or which_fn("git-cliff.exe")
        if cliff:
            _run([sys.executable, str(wt / "scripts" / "changelog.py"), cliff], cwd=wt, runner=runner)

    def require_clean_main() -> None:
        cur = _run(["git", "branch", "--show-current"], cwd=root, capture=True, runner=runner).stdout.strip()
        dirty = _run(["git", "status", "--porcelain"], cwd=root, capture=True, runner=runner).stdout.strip()
        if cur != "main" or dirty:
            raise FlowError("release requires a clean main checkout")

    def do_release_mr() -> None:
        require_clean_main()
        # A resumed run skips the bump step, so check the reused worktree here too.
        prepare_worktree_path(wt, root=root, runner=runner)
        _run(["git", "add", "-u"], cwd=wt, runner=runner)
        _run(["git", "commit", "-m", f"chore(release): prepare {tag}"], cwd=wt, runner=runner)
        _run(["git", "push", "-u", "origin", branch], cwd=wt, runner=runner)
        _run(
            [
                "glab",
                "mr",
                "create",
                "--source-branch",
                branch,
                "--target-branch",
                "main",
                "--title",
                f"chore(release): prepare {tag}",
                "--description",
                f"Release preparation for {tag}.\n\n**User gain:** Publishes Footnote {tag}.\n\n---\n{DEFAULT_SIGNATURE}\n",
                "--yes",
            ],
            cwd=wt,
            runner=runner,
        )
        _run(["glab", "mr", "merge", "--squash", "--remove-source-branch", "--yes"], cwd=wt, runner=runner)
        result = _run(["glab", "mr", "view", branch, "--output", "json"], cwd=wt, capture=True, runner=runner)
        try:
            merged = json.loads(result.stdout).get("state") == "merged"
        except (ValueError, AttributeError):
            merged = False
        if not merged:
            raise FlowError("release MR has not merged")
        _run(["git", "worktree", "remove", "--force", str(wt)], cwd=root, runner=runner)
        _run(["git", "fetch", "--prune", "origin", "main"], cwd=root, runner=runner)
        require_clean_main()
        _run(["git", "merge", "--ff-only", "origin/main"], cwd=root, runner=runner)

    def do_tag() -> None:
        require_clean_main()
        manifest = _run(["git", "show", "origin/main:Cargo.toml"], cwd=root, capture=True, runner=runner).stdout
        try:
            manifest_version = tomllib.loads(manifest)["workspace"]["package"]["version"]
        except (ValueError, KeyError, TypeError) as err:
            raise FlowError("invalid origin/main workspace version") from err
        if manifest_version != version:
            raise FlowError(f"origin/main version {manifest_version!r} does not match {version}")
        head = _run(["git", "rev-parse", "HEAD"], cwd=root, capture=True, runner=runner).stdout.strip()
        remote = _run(["git", "rev-parse", "origin/main"], cwd=root, capture=True, runner=runner).stdout.strip()
        if not head or head != remote:
            raise FlowError("main checkout does not match origin/main")
        tree = _run(["git", "rev-parse", "origin/main^{tree}"], cwd=root, capture=True, runner=runner).stdout.strip()
        if tree not in _common.stamped_trees(git_common_dir(root, runner), "full"):
            bash = release_local.find_git_bash()
            _run([bash, "scripts/check.sh", "--full"], cwd=root, env=STRICT_GATE, runner=runner)
        _run(["git", "tag", tag, "origin/main"], cwd=root, runner=runner)
        _run(["git", "push", "origin", tag], cwd=root, runner=runner)

    def do_build_publish() -> None:
        require_clean_main()
        head = _run(["git", "rev-parse", "HEAD"], cwd=root, capture=True, runner=runner).stdout.strip()
        tagged = _run(["git", "rev-parse", f"{tag}^{{commit}}"], cwd=root, capture=True, runner=runner).stdout.strip()
        if not head or head != tagged:
            raise FlowError("main checkout does not match release tag")
        cmd = [
            sys.executable,
            str(root / "scripts" / "release_local.py"),
            "--version",
            version,
            "--key-file",
            str(args.key_file),
            "--install-local",
        ]
        if args.with_smoke_test:
            cmd.append("--smoke-test")
        cmd.extend(release_flags())
        if args.resume:
            cmd.append("--resume")
        _run(cmd, cwd=root, runner=runner)

    def do_verify_live() -> None:
        _run([sys.executable, str(root / "scripts" / "github_bridge_release.py"), tag, "--check"], cwd=root, runner=runner)
        url = f"{release_local.GITLAB_PROJECT_URL}/-/releases/permalink/latest/downloads/Footnote-Setup-{version}-x64.exe"
        if not head_fn(url):
            raise FlowError(f"GitLab latest download URL check failed: {url}")

    run_step("preflight", do_preflight)
    run_step("bump_and_changelog", do_bump)
    run_step("release_mr", do_release_mr)
    run_step("tag", do_tag)
    run_step("build_sign_publish", do_build_publish)
    run_step("verify_live", do_verify_live)
    print(f"flow release {tag}: complete")
    return 0


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="command", required=True)

    p_check = sub.add_parser("check", help="Run scripts/check.sh with a tier flag")
    g = p_check.add_mutually_exclusive_group()
    g.add_argument("--fast", action="store_true")
    g.add_argument("--scoped", action="store_true")
    g.add_argument("--full", action="store_true")

    p_mr = sub.add_parser("mr", help="Validate MR hygiene and open a GitLab MR")
    p_mr.add_argument("branch")
    p_mr.add_argument("--issue", type=int, required=True)
    p_mr.add_argument("--title", required=True)
    p_mr.add_argument("--gain", required=True)
    p_mr.add_argument("--why", default="Addresses the tracked issue.")
    p_mr.add_argument("--change", action="append", default=[])
    p_mr.add_argument("--verification", default="bash scripts/check.sh")
    p_mr.add_argument("--verification-file")
    p_mr.add_argument("--not-verified", default="Nothing")
    p_mr.add_argument("--base", default="origin/main")
    p_mr.add_argument("--signature", default=DEFAULT_SIGNATURE)
    p_mr.add_argument("--draft", action="store_true")
    p_mr.add_argument("--dry-run", action="store_true")

    p_land = sub.add_parser("land", help="Combine disjoint MRs, run one full gate, squash-merge and clean up")
    p_land.add_argument("mrs", type=int, nargs="+")
    p_land.add_argument("--project")
    p_land.add_argument("--worktree", default=str(DEFAULT_GATE_WORKTREE))
    p_land.add_argument("--dry-run", action="store_true")
    p_land.add_argument("--apply", action="store_true")

    p_rel = sub.add_parser("release", help="Checkpointed resumable E2E release pipeline")
    p_rel.add_argument("version", nargs="?")
    p_rel.add_argument("--key-file", type=Path, default=release_local.DEFAULT_KEY_FILE)
    p_rel.add_argument("--resume", action="store_true")
    p_rel.add_argument("--dry-run", action="store_true")
    p_rel.add_argument("--with-smoke-test", action="store_true")
    p_rel.add_argument("--allow-missing-plugins", action="store_true")
    p_rel.add_argument("--no-linux", action="store_true", help="Release without Linux artifacts and dist installers")
    return ap


def main(argv: Sequence[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        if args.command == "check":
            return cmd_check(args)
        if args.command == "mr":
            return cmd_mr(args)
        if args.command == "land":
            return cmd_land(args)
        if args.command == "release":
            return cmd_release(args)
        raise FlowError(f"unknown command: {args.command}")
    except (FlowError, release_local.ReleaseError) as err:
        print(f"flow: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
