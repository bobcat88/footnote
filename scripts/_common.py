"""Stdlib helpers shared by the scripts in this folder: SHA-256, subprocess, git and version (#948).

A script loaded by path (`.githooks`, `importlib` in tests) must put this folder on `sys.path` before importing it.
"""

from __future__ import annotations

import hashlib
import os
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


def is_docs_only(paths: list[str]) -> bool:
    """Top-level Markdown and docs/ are never compiled; rules/ and skills/ are (include_str!)."""
    normed = [norm_path(p) for p in paths]
    return bool(normed) and all(p.startswith("docs/") or ("/" not in p and p.endswith(".md")) for p in normed)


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
