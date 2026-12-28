"""Stdlib helpers shared by the scripts in this folder: SHA-256, subprocess, git and version (#948).

A script loaded by path (`.githooks`, `importlib` in tests) must put this folder on `sys.path` before importing it.
"""

from __future__ import annotations

import hashlib
import os
from fnmatch import fnmatchcase
import re
import subprocess
from pathlib import Path
from typing import Callable, Mapping, Sequence

ROOT = Path(__file__).resolve().parent.parent
WORKSPACE_VERSION_RE = re.compile(r'\[workspace\.package\]\s*\nversion = "([^"]+)"')


def file_sha256_and_size(path: Path | str) -> tuple[str, int]:
    """Return (lowercase hex SHA-256, size in bytes), read in 1 MiB chunks."""
    h = hashlib.sha256()
    size = 0
    with Path(path).open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
            size += len(chunk)
    return h.hexdigest(), size


def file_sha256(path: Path | str) -> str:
    return file_sha256_and_size(path)[0]


def run_cmd(
    cmd: Sequence[str],
    *,
    error_cls: type[Exception],
    cwd: Path = ROOT,
    env: Mapping[str, str] | None = None,
    capture: bool = False,
    check: bool = True,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    errors: str | None = None,
    include_stdout_on_error: bool = False,
) -> subprocess.CompletedProcess[str]:
    """Run `cmd` as UTF-8 text with `env` added to the environment; raise `error_cls` when it cannot run or fails."""
    merged_env = dict(os.environ)
    if env:
        merged_env.update(env)
    decode = {} if errors is None else {"errors": errors}
    try:
        proc = runner(
            list(cmd),
            cwd=str(cwd),
            env=merged_env,
            text=True,
            encoding="utf-8",
            capture_output=capture,
            check=False,
            **decode,
        )
    except OSError as err:
        raise error_cls(f"failed to run {cmd[0]}: {err}") from err
    if check and proc.returncode != 0:
        output = proc.stderr or (proc.stdout if include_stdout_on_error else "")
        detail = output.strip() if capture and output else ""
        suffix = f": {detail}" if detail else ""
        raise error_cls(f"command failed ({proc.returncode}): {' '.join(cmd)}{suffix}")
    return proc


def git(
    *args: str,
    cwd: Path | str | None = None,
    check: bool = False,
    errors: str = "replace",
    timeout: float | None = None,
) -> subprocess.CompletedProcess[str]:
    """`git <args>` with captured UTF-8 output."""
    return subprocess.run(
        ["git", *args],
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors=errors,
        check=check,
        timeout=timeout,
    )


def git_ls_files(root: Path = ROOT, timeout: float | None = 30) -> list[str]:
    """Tracked files of `root`, as forward-slash paths."""
    proc = subprocess.run(["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True, timeout=timeout)
    return [p.decode("utf-8").replace("\\", "/") for p in proc.stdout.split(b"\0") if p]


def norm_path(path: str) -> str:
    """Forward slashes, no leading `./`."""
    p = path.replace("\\", "/")
    while p.startswith("./"):
        p = p[2:]
    return p


# Inputs that look like docs, data or Python but that Rust code or Rust tests compile or read, with the package that does.
RUST_INPUTS = (
    ("tools/extract.py", "footnote-library"),
    ("README.md", "footnote-core"),
    ("SECURITY.md", "footnote-core"),
    ("docs/benchmarks/memory-*.json", "footnote-memory"),
    ("docs/benchmarks/*.json", "footnote-search"),
    ("bench/datasets/fr_en_memory_eval_v1*.json", "footnote-memory"),
    ("bench/datasets/memory-hook-prompts/dataset.json", "footnote"),
    ("scripts/testdata/golden.sig", "footnote"),
    # Read by a root-crate test (src/app/tests.rs) while it sits in the Launcher workspace.
    ("apps/launcher/src-tauri/src/daemon.rs", "footnote"),
)
# Docs that the Python checks read: they are not compiled, but a change to them must not skip the gate.
PYTHON_CHECKED_DOCS = ("docs/ARCHITECTURE.md", "docs/gitlab-ci.hosted-backup.yml", "docs/wiki/*")


def rust_input_package(path: str) -> str | None:
    """The package that compiles or reads `path`, a file outside the Rust source folders; None for any other file."""
    normed = norm_path(path)
    return next((package for pattern, package in RUST_INPUTS if fnmatchcase(normed, pattern)), None)


def is_python_checked_doc(path: str) -> bool:
    normed = norm_path(path)
    return any(fnmatchcase(normed, pattern) for pattern in PYTHON_CHECKED_DOCS)


def is_docs_only(paths: list[str]) -> bool:
    """Top-level Markdown and docs/ that nothing compiles or checks; rules/ and skills/ are compiled (include_str!)."""
    normed = [norm_path(p) for p in paths]
    return bool(normed) and all(
        (p.startswith("docs/") or ("/" not in p and p.endswith(".md")))
        and rust_input_package(p) is None
        and not is_python_checked_doc(p)
        for p in normed
    )


# scripts/check.sh appends "<tree> <mode>" to this file in the common git dir when a gate run passed with nothing skipped.
STAMP = "footnote-gate-passed"
# For each gate mode a push needs, the stamped modes that ran at least the same steps.
STAMP_SATISFIES = {
    "full": {"full"},
    "rust-scoped": {"full", "rust-scoped"},
    "python-only": {"full", "rust-scoped", "python-only"},
    "docs": {"full", "rust-scoped", "python-only", "docs", "launcher-only"},
    "launcher-only": {"full", "launcher-only"},
    "release-prep": {"full", "release-prep"},
}


def stamped_trees(common_dir: Path, required: str) -> set[str]:
    """Trees whose stamped gate mode covers `required`. A line without a mode (the old format) covers nothing."""
    try:
        text = (common_dir / STAMP).read_text(encoding="utf-8")
    except OSError:
        return set()
    accepted = STAMP_SATISFIES.get(required, {"full"})
    return {fields[0] for fields in map(str.split, text.splitlines()) if len(fields) == 2 and fields[1] in accepted}


def normalize_version(version: str, *, pattern: re.Pattern[str], error_cls: type[Exception], message: str) -> str:
    """Drop an optional leading 'v'; raise `error_cls(message.format(version))` unless the rest matches `pattern`."""
    cleaned = version.strip().removeprefix("v")
    if not pattern.fullmatch(cleaned):
        raise error_cls(message.format(version))
    return cleaned


def workspace_version(root: Path = ROOT, error_cls: type[Exception] = RuntimeError) -> str:
    """[workspace.package].version from Cargo.toml, as written."""
    cargo_toml = root / "Cargo.toml"
    match = WORKSPACE_VERSION_RE.search(cargo_toml.read_text(encoding="utf-8"))
    if not match:
        raise error_cls(f"could not find [workspace.package] version in {cargo_toml}")
    return match.group(1)
