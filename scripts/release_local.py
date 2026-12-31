#!/usr/bin/env python3
"""Local Windows release workflow bypassing GitLab CI (#ci-quota).

Validates version/wiki/git/signing-key preconditions, builds Windows release
artifacts, packages and Ed25519-signs them with scripts/sign_release.py,
verifies signatures against the pinned public key, and publishes to the
GitLab wiki, GitLab Releases (glab), and the GitHub mirror (gh).
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
import zipfile
from pathlib import Path, PureWindowsPath
from typing import Callable, Mapping, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
import install_local  # noqa: E402
from _common import file_sha256  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_KEY_FILE = Path("~/.footnote-signing/release-signing-key.hex")
DEFAULT_OUT_DIR = Path("target/release-local")
RELEASE_PUBLIC_KEY = "4a08bd33adfabb61a2965677d0bf6fdd1ad6419a1643683b79acd028800d4e41"
INNO_URL = "https://github.com/jrsoftware/issrc/releases/download/is-6_7_3/innosetup-6.7.3.exe"
INNO_SHA256 = "9c73c3bae7ed48d44112a0f48e66742c00090bdb5bef71d9d3c056c66e97b732"
WIKI_REMOTE = "https://gitlab.com/johanproust/footnote.wiki.git"
GITLAB_PROJECT_URL = "https://gitlab.com/johanproust/footnote"
GITLAB_PROJECT_PATH = "johanproust%2Ffootnote"
GITLAB_PROJECT_ID = "89605021"
GENERIC_PACKAGE_URL = f"https://gitlab.com/api/v4/projects/{GITLAB_PROJECT_ID}/packages/generic/footnote"
BUILD_MANIFEST = "build-manifest.json"
# Who publishes a tag: this script writes "local", the `publish` job of .gitlab-ci.yml writes "ci"; each refuses the other.
PUBLISHER_FILE = "publisher.txt"
# The third-party DLLs this release ships without building them: copied from the local plugin folders only when they are
# byte for byte the ones of the signed v0.42.1 release. Update a pin in a reviewed change when the dependency moves.
PREBUILT_PLUGIN_PINS = {
    "pdfium.dll": "42d87f68957d745ce9377dfb1d8d63691e19082a7ec29ff421d22779d3142b29",
    "onnxruntime.dll": "aa7737cc5c987286f09f6f12304fa786ea697b11b4ca7ab59a027ff4ce343a9c",
}
LINUX_TARGET = "x86_64-unknown-linux-gnu"
WINDOWS_TARGET = "x86_64-pc-windows-msvc"
# dist-workspace.toml: the Linux builds run on ubuntu:24.04, so a newer WSL distro would raise the floor users need.
LINUX_GLIBC_FLOOR = "2.39"
_WSL_PREAMBLE = (
    "set -euo pipefail; "
    'export PATH="$HOME/.cargo/bin:$PATH"; '
    'glibc="$(getconf GNU_LIBC_VERSION | cut -d" " -f2)"; '
    f'if [ "$(printf "%s\\n" "$glibc" {LINUX_GLIBC_FLOOR} | sort -V | tail -n1)" != {LINUX_GLIBC_FLOOR} ]; then '
    f'echo "WSL glibc $glibc is newer than {LINUX_GLIBC_FLOOR}; set FOOTNOTE_WSL_DISTRO to an ubuntu-24.04 distro" >&2; '
    "exit 1; fi; "
)
GITHUB_REPO = "bobcat88/footnote"
GITLAB_UPLOAD_ATTEMPTS = 4
GITLAB_UPLOAD_WORKERS = 4
GGUF_BUILD_ATTEMPTS = 2
GITHUB_UPLOAD_ATTEMPTS = 3
GITHUB_UPLOAD_BATCH_SIZE = 8
VERSION_RE = re.compile(r"^\d+\.\d+\.\d+$")
_GGUF_VERSION_PROBE_CODE = (
    "import ctypes, os, sys; "
    "dll_path, dep_dir = sys.argv[1], sys.argv[2]; "
    "add_dir = getattr(os, 'add_dll_directory', None); "
    "handle = add_dir(dep_dir) if add_dir else None; "
    "lib = ctypes.CDLL(dll_path); "
    "fn = lib.footnote_gguf_engine_version; "
    "fn.argtypes = []; "
    "fn.restype = ctypes.c_char_p; "
    "raw = fn(); "
    "print(raw.decode('utf-8') if raw else '')"
)


class ReleaseError(Exception):
    """Actionable failure in the local release workflow."""


def normalize_version(version: str) -> str:
    """Drop an optional leading 'v' and validate X.Y.Z semver."""
    return _common.normalize_version(
        version, pattern=VERSION_RE, error_cls=ReleaseError,
        message="invalid release version {!r}; expected X.Y.Z or vX.Y.Z",
    )


def workspace_version(root: Path = ROOT) -> str:
    """Read [workspace.package].version from Cargo.toml."""
    return normalize_version(_common.workspace_version(root, error_cls=ReleaseError))


def extract_changelog_notes(changelog_path: Path, version: str) -> str:
    """Extract the CHANGELOG.md section for `version` (with or without leading v)."""
    ver = normalize_version(version)
    if not changelog_path.is_file():
        raise ReleaseError(f"changelog not found: {changelog_path}")
    lines = changelog_path.read_text(encoding="utf-8").splitlines()
    heading_re = re.compile(rf"^##\s+\[?v?{re.escape(ver)}\]?(?:\s|$|-)")
    start: int | None = None
    end = len(lines)
    for idx, line in enumerate(lines):
        if start is None:
            if heading_re.match(line):
                start = idx + 1
        elif line.startswith("## "):
            end = idx
            break
    if start is None:
        raise ReleaseError(f"no CHANGELOG.md section found for version {ver}")
    body = "\n".join(lines[start:end]).strip()
    if not body:
        raise ReleaseError(f"CHANGELOG.md section for version {ver} is empty")
    return body + "\n"


def _git_install_roots(git_path: Path) -> list[Path]:
    """Return Git-for-Windows install roots only for recognized bin/cmd layouts."""
    parent = git_path.parent
    parent_name = parent.name.lower()
    if parent_name == "cmd":
        return [parent.parent]
    if parent_name == "bin":
        grand = parent.parent
        if grand.name.lower() in {"mingw64", "mingw32", "clangarm64"}:
            return [grand.parent]
        return [grand]
    return []


def _is_windows() -> bool:
    return os.name == "nt"


def _is_wsl_system_bash(path_str: str) -> bool:
    p = PureWindowsPath(path_str)
    return p.name.lower() == "bash.exe" and p.parent.name.lower() in {"system32", "syswow64", "windowsapps"}


def find_git_bash(
    which_fn: Callable[[str], str | None] = shutil.which,
    *,
    platform_name: str | None = None,
    env: Mapping[str, str] | None = None,
) -> str:
    """Prefer Git Bash over WSL bash.exe on Windows so env vars like WIKI_REMOTE propagate."""
    if (platform_name or os.name) == "nt":
        candidates: list[Path] = []
        git_exe = which_fn("git")
        if git_exe:
            git_raw = Path(git_exe)
            try:
                resolved = git_raw.resolve()
            except OSError:
                resolved = git_raw
            git_paths = [resolved, git_raw] if resolved != git_raw else [git_raw]
            for git_path in git_paths:
                for git_root in _git_install_roots(git_path):
                    candidates.extend((git_root / "bin" / "bash.exe", git_root / "usr" / "bin" / "bash.exe"))
        env_map = os.environ if env is None else env
        local_app_data = env_map.get("LOCALAPPDATA")
        if local_app_data:
            per_user = Path(local_app_data) / "Programs" / "Git"
            candidates.extend((per_user / "bin" / "bash.exe", per_user / "usr" / "bin" / "bash.exe"))
        candidates.extend(
            (
                Path(r"C:\Program Files\Git\bin\bash.exe"),
                Path(r"C:\Program Files\Git\usr\bin\bash.exe"),
            )
        )
        seen: set[Path] = set()
        for candidate in candidates:
            if candidate in seen:
                continue
            seen.add(candidate)
            if candidate.is_file():
                return str(candidate)
        fallback = which_fn("bash")
        if fallback and not _is_wsl_system_bash(fallback):
            return fallback
        raise ReleaseError("Git Bash not found; install Git for Windows or add its bin directory to PATH")
    return which_fn("bash") or "bash"


def find_launcher_exe(root: Path, target_dir: Path) -> Path | None:
    """Locate footnote-launcher.exe under CARGO_TARGET_DIR or apps/launcher/src-tauri/target."""
    candidates = [
        target_dir / "release" / "footnote-launcher.exe",
        root / "apps" / "launcher" / "src-tauri" / "target" / "release" / "footnote-launcher.exe",
    ]
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def collect_vcrt_dlls(dst_dir: Path, search_dirs: Sequence[Path] | None = None) -> list[Path]:
    """Copy required VC++ CRT DLLs from System32 or an existing per-user Footnote install."""
    if search_dirs is None:
        sys32 = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32"
        local_app_data = os.environ.get("LOCALAPPDATA")
        installed_dir = (
            Path(local_app_data) / "Programs" / "footnote"
            if local_app_data
            else Path.home() / "AppData" / "Local" / "Programs" / "footnote"
        )
        search_dirs = [sys32, installed_dir]
    copied: list[Path] = []
    for dll_name in ("vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll", "msvcp140_1.dll", "vcomp140.dll"):
        for directory in search_dirs:
            src_dll = directory / dll_name
            if src_dll.is_file():
                dst = dst_dir / dll_name
                shutil.copy2(src_dll, dst)
                copied.append(dst)
                break
    return copied


def clean_stale_artifacts(out_dir: Path) -> list[Path]:
    """Remove previous-version installers, zips, DLLs, and checksums from `out_dir`."""
    if not out_dir.is_dir():
        return []
    removed: list[Path] = []
    seen: set[Path] = set()
    for pattern in (
        "Footnote-Setup-*.exe*", "footnote-x86_64-*.zip*", "*.dll*", "*.so*", "sha256.sum", "plugins-manifest.json*",
        "*.tar.xz*", "*.tar.gz*", "footnote-installer.*", "dist-manifest.json*", BUILD_MANIFEST,
    ):
        for path in sorted(out_dir.glob(pattern)):
            if path not in seen and path.is_file():
                seen.add(path)
                path.unlink()
                removed.append(path)
    return removed


def _gguf_target_dir(root: Path, env: Mapping[str, str] | None = None) -> Path:
    """Return a short Cargo target dir on Windows to avoid CMake MAX_PATH failures in gguf-runtime."""
    source_env = os.environ if env is None else env
    explicit = source_env.get("CARGO_TARGET_DIR")
    if explicit:
        p = Path(explicit)
        return p if p.is_absolute() else (root / p)
    default_target = root / "crates" / "gguf-runtime" / "target"
    if _is_windows() and len(str(default_target)) > 24 and root.anchor:
        return Path(root.anchor) / ".fn-gguf"
    return default_target


def _check_pin(path: Path, name: str) -> None:
    actual = file_sha256(path)
    if actual != PREBUILT_PLUGIN_PINS.get(name):
        raise ReleaseError(f"{name} at {path} does not match its pinned SHA-256 (got {actual})")


def require_prebuilt_plugins(out_dir: Path, *, allow_missing: bool) -> None:
    """Every prebuilt DLL in `out_dir` must match its pin; all must be there unless `allow_missing`."""
    for name in PREBUILT_PLUGIN_PINS:
        path = out_dir / name
        if path.is_file():
            _check_pin(path, name)
        elif not allow_missing:
            raise ReleaseError(f"{name} is missing (pass --allow-missing-plugins to release without it)")


def collect_local_plugin_dlls(
    out_dir: Path,
    *,
    local_app_data: Path | None = None,
    target_dir: Path | None = None,
    dry_run: bool = False,
    prebuilt_only: bool = False,
) -> list[Path]:
    """Copy available local Windows plugin DLLs into `out_dir` for signing and upload.

    `pdfium.dll` and `onnxruntime.dll` are copied only when they match `PREBUILT_PLUGIN_PINS`.

    When `prebuilt_only=True`, only those externally-supplied prebuilt DLLs are copied so a fresh `build_artifacts()`
    run is never contaminated with stale locally installed Vulkan or GGUF DLLs.
    """
    if dry_run:
        kind = "prebuilt local plugin DLLs" if prebuilt_only else "local plugin DLLs"
        print(f"[dry-run] collect {kind} into {out_dir}")
        return []

    if local_app_data is None:
        env_lad = os.environ.get("LOCALAPPDATA")
        local_app_data = Path(env_lad) if env_lad else Path.home() / "AppData" / "Local"

    plugin_sources: list[tuple[str, tuple[Path, ...]]] = [
        ("pdfium.dll", (local_app_data / "footnote" / "plugins" / "pdfium" / "pdfium.dll",)),
        ("onnxruntime.dll", (local_app_data / "footnote" / "plugins" / "onnxruntime" / "onnxruntime.dll",)),
    ]

    if not prebuilt_only:
        default_target = target_dir is None
        explicit_target = bool(os.environ.get("CARGO_TARGET_DIR"))
        if target_dir is None:
            raw_target = os.environ.get("CARGO_TARGET_DIR")
            if raw_target:
                p = Path(raw_target)
                target_dir = p if p.is_absolute() else (ROOT / p)
            else:
                target_dir = ROOT / "target"
        release_dir = target_dir / "release"

        gguf_candidates: list[Path] = []
        if default_target:
            gguf_candidates.append(_gguf_target_dir(ROOT) / "release" / "footnote_gguf.dll")
            gguf_candidates.append(ROOT / "crates" / "gguf-runtime" / "target" / "release" / "footnote_gguf.dll")
        gguf_candidates.extend(
            [
                release_dir / "footnote_gguf.dll",
                local_app_data / "footnote" / "plugins" / "gguf-runtime" / "footnote_gguf.dll",
                local_app_data / "footnote" / "plugins" / "gguf" / "footnote_gguf.dll",
                local_app_data / "Programs" / "footnote" / "footnote_gguf.dll",
                release_dir / "footnote_gguf_runtime.dll",
                local_app_data / "footnote" / "plugins" / "gguf-runtime" / "footnote_gguf_runtime.dll",
                local_app_data / "footnote" / "plugins" / "gguf" / "footnote_gguf_runtime.dll",
                local_app_data / "Programs" / "footnote" / "footnote_gguf_runtime.dll",
            ]
        )

        lang_cpp_candidates: list[Path] = []
        # With CARGO_TARGET_DIR set, the crate-local target/ can only hold a stale build.
        if default_target and not explicit_target:
            lang_cpp_candidates.append(ROOT / "crates" / "lang-cpp" / "target" / "release" / "footnote_lang_cpp.dll")
        lang_cpp_candidates.extend(
            [
                release_dir / "footnote_lang_cpp.dll",
                local_app_data / "footnote" / "plugins" / "lang-cpp" / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll",
                local_app_data / "footnote" / "plugins" / "lang-cpp" / "footnote_lang_cpp.dll",
            ]
        )

        plugin_sources = [
            ("ggml-vulkan.dll", (local_app_data / "footnote" / "gpu" / "ggml-vulkan.dll",)),
            *plugin_sources,
            ("footnote-gguf-runtime-x86_64-pc-windows-msvc.dll", tuple(gguf_candidates)),
            ("footnote-lang-cpp-x86_64-pc-windows-msvc.dll", tuple(lang_cpp_candidates)),
        ]

    out_dir.mkdir(parents=True, exist_ok=True)
    copied: list[Path] = []
    for dst_name, candidates in plugin_sources:
        dst = out_dir / dst_name
        if dst.is_file():
            continue
        for src in candidates:
            if src.is_file():
                if dst_name in PREBUILT_PLUGIN_PINS:
                    _check_pin(src, dst_name)
                shutil.copy2(src, dst)
                copied.append(dst)
                break

    if not prebuilt_only:
        gguf_plugin_dir = local_app_data / "footnote" / "plugins" / "gguf-runtime"
        if gguf_plugin_dir.is_dir():
            for name in ("footnote_gguf.dll", "llama.dll", "ggml.dll", "ggml-base.dll"):
                src = gguf_plugin_dir / name
                dst = out_dir / name
                if src.is_file() and not dst.is_file():
                    shutil.copy2(src, dst)
                    copied.append(dst)
            for src in sorted(gguf_plugin_dir.glob("ggml-cpu-*.dll")):
                dst = out_dir / src.name
                if src.is_file() and not dst.is_file():
                    shutil.copy2(src, dst)
                    copied.append(dst)
    return copied


def find_inno_setup(which_fn: Callable[[str], str | None] = shutil.which) -> Path | None:
    """Locate Inno Setup ISCC.exe on PATH or at standard per-machine/per-user Windows paths."""
    for candidate in ("iscc", "ISCC.exe"):
        found = which_fn(candidate)
        if found:
            return Path(found)
    candidates = [Path(r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe")]
    local_app_data = os.environ.get("LOCALAPPDATA")
    if local_app_data:
        candidates.append(Path(local_app_data) / "Programs" / "Inno Setup 6" / "ISCC.exe")
    else:
        candidates.append(Path.home() / "AppData" / "Local" / "Programs" / "Inno Setup 6" / "ISCC.exe")
    for path in candidates:
        if path.is_file():
            return path
    return None


def write_sha256_file(path: Path) -> Path:
    """Write `<file>.sha256` beside `path` and return its path."""
    digest = file_sha256(path)
    out = path.with_name(path.name + ".sha256")
    out.write_text(f"{digest}  {path.name}\n", encoding="ascii", newline="\n")
    return out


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
        cmd, error_cls=ReleaseError, cwd=cwd, env=env, capture=capture, check=check, runner=runner,
    )


def _cargo(
    cmd: Sequence[str],
    *,
    root: Path,
    env: Mapping[str, str] | None = None,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> None:
    """A cargo build with install_local's sccache retry; `env` is added to the environment."""

    def run(command, env, cwd, check):
        if runner is subprocess.run:
            return install_local.run_teed(command, {**os.environ, **env}, cwd=cwd)
        return runner(command, env=env, cwd=cwd, check=check)

    try:
        code = install_local.cargo_retry(cmd, env or {}, cwd=root, runner=run)
    except OSError as err:
        raise ReleaseError(f"failed to run {cmd[0]}: {err}") from err
    if code != 0:
        raise ReleaseError(f"command failed with exit code {code}: {' '.join(cmd)}")


def validate_preconditions(
    root: Path,
    key_file: Path,
    *,
    dry_run: bool,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> None:
    """Validate version consistency, wiki readiness, clean git tree, and key existence."""
    _run([sys.executable, str(root / "scripts" / "next-version.py"), "--check"], cwd=root, runner=runner)
    _run([sys.executable, str(root / "scripts" / "check_wiki.py"), "--release"], cwd=root, runner=runner)

    status = _run(["git", "status", "--porcelain"], cwd=root, capture=True, runner=runner).stdout.strip()
    if status and not dry_run:
        raise ReleaseError("git working tree is not clean; commit or stash changes before releasing")
    if status and dry_run:
        print("[dry-run] note: git working tree has uncommitted changes (ignored in --dry-run)")

    resolved_key = key_file.expanduser()
    if not resolved_key.is_file():
        raise ReleaseError(f"signing key file not found: {resolved_key}")


def _copy_if_exists(src: Path, dst_dir: Path) -> Path | None:
    if not src.is_file():
        return None
    dst = dst_dir / src.name
    shutil.copy2(src, dst)
    return dst


def _launcher_needs_npm_ci(launcher_dir: Path) -> bool:
    """Return False when node_modules already has Tauri and matches package-lock.json mtime."""
    lockfile = launcher_dir / "package-lock.json"
    installed_lock = launcher_dir / "node_modules" / ".package-lock.json"
    tauri_bins = (
        launcher_dir / "node_modules" / ".bin" / "tauri.cmd",
        launcher_dir / "node_modules" / ".bin" / "tauri",
    )
    if not any(b.is_file() for b in tauri_bins) or not installed_lock.is_file():
        return True
    if lockfile.is_file() and installed_lock.stat().st_mtime < lockfile.stat().st_mtime:
        return True
    return False


def _find_llvm_objdump(which_fn: Callable[[str], str | None] = shutil.which) -> str | None:
    objdump = which_fn("llvm-objdump") or which_fn("llvm-objdump.exe")
    if objdump is None and _is_windows():
        default_objdump = Path(r"C:\Program Files\LLVM\bin\llvm-objdump.exe")
        if default_objdump.is_file():
            objdump = str(default_objdump)
    return objdump


def verify_built_engine(
    engine_exe: Path,
    *,
    vulkan_enabled: bool,
    which_fn: Callable[[str], str | None] = shutil.which,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> None:
    """Check built footnote.exe does not statically import llama/ggml and carries the Vulkan pin when built."""
    objdump = _find_llvm_objdump(which_fn=which_fn)
    if objdump is None:
        raise ReleaseError(
            "llvm-objdump not found; cannot verify footnote.exe imports "
            "(install LLVM and add llvm-objdump to PATH)"
        )
    proc = _run([objdump, "-p", str(engine_exe)], cwd=engine_exe.parent, capture=True, runner=runner)
    for line in proc.stdout.splitlines():
        if "DLL Name:" in line and re.search(r"llama|ggml", line, re.IGNORECASE):
            raise ReleaseError(f"footnote.exe imports a llama.cpp library at start: {line.strip()}")
    if vulkan_enabled:
        with tempfile.TemporaryDirectory(prefix="footnote-pincheck-") as pin_dir:
            proc = _run(
                [str(engine_exe), "plugins", "install", "gpu-vulkan"],
                cwd=engine_exe.parent,
                env={"FOOTNOTE_STATE_DIR": pin_dir},
                capture=True,
                runner=runner,
            )
        combined = f"{proc.stdout}\n{proc.stderr}"
        if "SHA-256 pinned in this engine" not in combined:
            raise ReleaseError("built footnote.exe is missing the pinned Vulkan module SHA-256")


def install_built_locally(
    root: Path,
    engine_exe: Path,
    launcher_exe: Path | None,
    *,
    expect_gpu_module: bool,
    install_dir: Path | None = None,
) -> list[Path]:
    """Rotate and install already-built release binaries without recompiling."""
    dest_dir = install_dir if install_dir is not None else install_local.default_install_dir()
    installed: list[Path] = []
    installed_engine = install_local.install_binary(engine_exe, dest_dir)
    install_local.verify_installed(installed_engine, expect_gpu_module=expect_gpu_module)
    installed.append(installed_engine)
    if launcher_exe is not None and launcher_exe.is_file():
        installed.append(install_local.install_launcher(launcher_exe, dest_dir))
    return installed


def refresh_local_installed_plugins(
    engine_exe: Path,
    out_dir: Path,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> list[str]:
    """Refresh already-installed local plugins offline from freshly signed artifacts in out_dir."""
    if not engine_exe.is_file() or not out_dir.is_dir():
        return []
    listed = _run(
        [str(engine_exe), "plugins", "list"],
        cwd=engine_exe.parent,
        capture=True,
        check=False,
        runner=runner,
    )
    if listed.returncode != 0:
        print(
            f"warning: could not list installed plugins to refresh: {listed.stderr.strip()}",
            file=sys.stderr,
        )
        return []
    try:
        payload = json.loads(listed.stdout)
    except ValueError as err:
        print(f"warning: invalid JSON from plugins list: {err}", file=sys.stderr)
        return []
    plugins = payload.get("plugins") if isinstance(payload, dict) else None
    if not isinstance(plugins, list):
        return []
    due = [
        p
        for p in plugins
        if isinstance(p, dict)
        and p.get("installed")
        and p.get("needs_upgrade")
        and (p.get("policy") or {}).get("action") != "forbid"
        and not (p.get("policy") or {}).get("error")
        and not (p.get("id") == "gpu-vulkan" and p.get("enabled") is False)
    ]
    if not due:
        return []
    if any(len(p.get("files") or []) > 1 for p in due):
        _run(
            [str(engine_exe), "gpu", "restart"],
            cwd=engine_exe.parent,
            capture=True,
            check=False,
            runner=runner,
        )
    refreshed: list[str] = []
    for p in due:
        pid = str(p.get("id") or "")
        files = p.get("files") or []
        if not pid or not files:
            continue
        missing = [
            f
            for f in files
            if not (out_dir / f).is_file() or not (out_dir / f"{f}.sig").is_file()
        ]
        if missing:
            print(
                f"warning: skipping offline refresh of {pid}; missing signed artifact(s) in {out_dir}: {', '.join(missing)}",
                file=sys.stderr,
            )
            continue
        asset = out_dir / files[0]
        sig = out_dir / f"{files[0]}.sig"
        res = _run(
            [
                str(engine_exe),
                "plugins",
                "install",
                pid,
                "--yes",
                "--from",
                str(asset),
                "--sig",
                str(sig),
            ],
            cwd=engine_exe.parent,
            capture=True,
            check=False,
            runner=runner,
        )
        if res.returncode == 0:
            refreshed.append(pid)
        else:
            print(
                f"warning: offline refresh of {pid} failed (exit {res.returncode}): {res.stderr.strip()}",
                file=sys.stderr,
            )
    return refreshed


def _find_gguf_out_dirs(build_roots: Sequence[Path]) -> tuple[Path | None, Path | None, Path | None]:
    """Return `(backends_dir, bin_dir, vulkan_src)` from the first build root with llama.cpp output."""
    for build_root in build_roots:
        if not build_root.is_dir():
            continue
        backend_dirs = sorted(
            (p for p in build_root.glob("**/out/backends") if p.is_dir()),
            key=lambda p: p.stat().st_mtime,
        )
        if backend_dirs:
            backends_dir = backend_dirs[-1]
            bin_dir = backends_dir.parent / "bin"
            vk_src = next(
                (
                    p
                    for p in (backends_dir / "ggml-vulkan.dll", bin_dir / "ggml-vulkan.dll")
                    if p.is_file()
                ),
                None,
            )
            return backends_dir, bin_dir, vk_src
    for build_root in build_roots:
        if not build_root.is_dir():
            continue
        vk_candidates = sorted(
            (p for p in build_root.rglob("ggml-vulkan.dll") if p.is_file()),
            key=lambda p: p.stat().st_mtime,
        )
        if vk_candidates:
            vk_src = vk_candidates[-1]
            if vk_src.parent.name == "backends":
                return vk_src.parent, vk_src.parent.parent / "bin", vk_src
            if vk_src.parent.name == "bin":
                return vk_src.parent.parent / "backends", vk_src.parent, vk_src
            return vk_src.parent, vk_src.parent, vk_src
    return None, None, None


def _win_to_wsl_path(path: Path | PureWindowsPath) -> str:
    """Convert an absolute Windows drive path (`D:\\foo\\bar`) to its WSL mount path (`/mnt/d/foo/bar`)."""
    raw = str(path)
    if _is_windows() or not (len(raw) >= 2 and raw[1] == ":" and raw[0].isalpha()):
        raw = str(path.resolve())
    if len(raw) >= 2 and raw[1] == ":" and raw[0].isalpha():
        drive = raw[0].lower()
        rest = raw[2:].replace("\\", "/").lstrip("/")
        return f"/mnt/{drive}/{rest}" if rest else f"/mnt/{drive}"
    return raw.replace("\\", "/")


def _wsl_cmd(script: str) -> list[str]:
    distro = os.environ.get("FOOTNOTE_WSL_DISTRO")
    return ["wsl", *(["-d", distro] if distro else []), "-e", "bash", "-lc", script]


def build_dist_artifacts(
    root: Path,
    version: str,
    out_dir: Path,
    *,
    target_dir: Path,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> list[Path]:
    """dist's archives and shell/PowerShell installers, as the CI release builds them: Linux in WSL, Windows here, then
    the global files. The installers carry each archive's checksum, so dist's Windows zip replaces the hand-made one."""
    tag = f"v{version}"
    workspace_dist_dir = root / "target" / "distrib"
    dist_dir = target_dir / "distrib"
    same_dist = dist_dir.resolve() == workspace_dist_dir.resolve()
    # Linux output is staged apart and merged before the global step, so the Windows build cannot clear it.
    linux_dir = target_dir / "distrib-linux"
    folders = (workspace_dist_dir, linux_dir) if same_dist else (workspace_dist_dir, dist_dir, linux_dir)
    for folder in folders:
        shutil.rmtree(folder, ignore_errors=True)
        folder.mkdir(parents=True, exist_ok=True)
    dist_env = {"CARGO_TARGET_DIR": str(target_dir)}
    try:
        # cargo-dist 0.34.0 reads gitlab-hosting-dist-manifest.json from <root>/target/distrib even when CARGO_TARGET_DIR is set.
        _run(
            [sys.executable, str(root / "scripts" / "dist_gitlab_hosting.py"), tag, "--dist-dir", str(workspace_dist_dir)],
            cwd=root,
            runner=runner,
        )
        if not same_dist:
            shutil.copy2(
                workspace_dist_dir / "gitlab-hosting-dist-manifest.json",
                dist_dir / "gitlab-hosting-dist-manifest.json",
            )
        wsl_root = _win_to_wsl_path(root)
        linux_script = (
            _WSL_PREAMBLE
            + "tmp=/tmp/footnote-dist-linux; "
            + 'trap "rm -rf $tmp" EXIT; '
            + 'rm -rf "$tmp" && mkdir -p "$tmp/distrib"; '
            + f"out={shlex.quote(_win_to_wsl_path(linux_dir))}; "
            + f"root={shlex.quote(wsl_root)}; "
            + 'cp "$root/target/distrib/gitlab-hosting-dist-manifest.json" "$tmp/distrib/"; '
            + 'cd "$root"; '
            + f'CARGO_TARGET_DIR="$tmp" dist build --tag={tag} --print=linkage --output-format=json --artifacts=local '
            + f'--target={LINUX_TARGET} > "$tmp/manifest.json"; '
            + 'for d in "$tmp/distrib" "$root/target/distrib"; do '
            + '  if [ -d "$d" ]; then '
            + '    find "$d" -maxdepth 1 -type f ! -name "gitlab-hosting-dist-manifest.json" -exec cp {} "$out/" \\; ; '
            + '  fi; '
            + 'done; '
            + f'cp "$tmp/manifest.json" "$out/{LINUX_TARGET}-dist-manifest.json"'
        )
        _run(_wsl_cmd(linux_script), cwd=root, runner=runner)
        for args, manifest in (
            (["--print=linkage", "--artifacts=local", f"--target={WINDOWS_TARGET}"], f"{WINDOWS_TARGET}-dist-manifest.json"),
            (["--artifacts=global"], "dist-manifest.json"),
        ):
            if manifest == "dist-manifest.json":
                shutil.copytree(linux_dir, workspace_dist_dir, dirs_exist_ok=True)
                if not same_dist:
                    shutil.copytree(linux_dir, dist_dir, dirs_exist_ok=True)
            proc = _run(
                ["dist", "build", f"--tag={tag}", "--output-format=json", *args],
                cwd=root, env=dist_env, capture=True, runner=runner,
            )
            (workspace_dist_dir / manifest).write_text(proc.stdout, encoding="utf-8", newline="\n")
            if not same_dist:
                (dist_dir / manifest).write_text(proc.stdout, encoding="utf-8", newline="\n")
                for src in dist_dir.iterdir():
                    if src.is_file() and src.name != "gitlab-hosting-dist-manifest.json":
                        shutil.copy2(src, workspace_dist_dir / src.name)

        package_url = f'{GENERIC_PACKAGE_URL}/{version}"'
        for name in ("footnote-installer.sh", "footnote-installer.ps1"):
            installer = workspace_dist_dir / name
            if not installer.is_file() or package_url not in installer.read_text(encoding="utf-8"):
                raise ReleaseError(f"dist's {name} is missing or does not download from the generic package {version}")
        for name in (f"footnote-{LINUX_TARGET}.tar.xz", f"footnote-{WINDOWS_TARGET}.zip"):
            if not (workspace_dist_dir / name).is_file():
                raise ReleaseError(f"dist did not produce {name}")

        out_dir.mkdir(parents=True, exist_ok=True)
        copied: list[Path] = []
        for src in sorted(workspace_dist_dir.iterdir()):
            # package_and_sign writes every checksum and sha256.sum itself, over the whole release.
            # The merged dist-manifest.json is part of the release, as in CI; the per-platform ones are not.
            if not src.is_file() or src.name.endswith(("-dist-manifest.json", ".sha256")) or src.name == "sha256.sum":
                continue
            shutil.copy2(src, out_dir / src.name)
            copied.append(out_dir / src.name)
        return copied
    finally:
        if not same_dist:
            shutil.rmtree(workspace_dist_dir, ignore_errors=True)


def verify_release_tag(
    root: Path,
    version: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> None:
    """Require both local and remote tag `v{version}` to exist and point to HEAD."""
    tag = f"v{normalize_version(version)}"
    head = head_commit(root, runner=runner)
    local_proc = _run(
        ["git", "rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}"],
        cwd=root,
        capture=True,
        check=False,
        runner=runner,
    )
    local_sha = local_proc.stdout.strip()
    if local_proc.returncode != 0 or not local_sha:
        raise ReleaseError(f"local tag {tag} does not exist; tag HEAD before publishing")
    if local_sha != head:
        raise ReleaseError(f"local tag {tag} ({local_sha}) does not equal HEAD ({head})")

    remote_proc = _run(
        ["git", "ls-remote", "origin", f"refs/tags/{tag}^{{}}", f"refs/tags/{tag}"],
        cwd=root,
        capture=True,
        check=False,
        runner=runner,
    )
    if remote_proc.returncode != 0:
        detail = (remote_proc.stderr or remote_proc.stdout or "").strip()
        raise ReleaseError(f"could not check remote tag {tag} on origin: {detail}")
    refs: dict[str, str] = {}
    for line in remote_proc.stdout.splitlines():
        parts = line.split()
        if len(parts) == 2:
            refs[parts[1]] = parts[0]
    remote_sha = refs.get(f"refs/tags/{tag}^{{}}") or refs.get(f"refs/tags/{tag}")
    if not remote_sha:
        raise ReleaseError(f"remote tag {tag} does not exist on origin; push {tag} before publishing")
    if remote_sha != head:
        raise ReleaseError(f"remote tag {tag} ({remote_sha}) does not equal HEAD ({head})")


def check_release_tools(
    *,
    no_installer: bool,
    no_linux: bool,
    no_plugins: bool,
    allow_missing_plugins: bool = False,
    skip_build: bool = False,
    skip_publish: bool = False,
    which_fn: Callable[[str], str | None] = shutil.which,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> None:
    """Fail before the release is tagged or built when a tool or pinned DLL it needs is missing."""
    if which_fn("openssl") is None:
        raise ReleaseError("openssl not found on PATH; install OpenSSL 3 for signing and verification")
    if not skip_build:
        if which_fn("cargo") is None:
            raise ReleaseError("cargo not found on PATH; install Rust toolchain before building")
        if _find_llvm_objdump(which_fn=which_fn) is None:
            raise ReleaseError(
                "llvm-objdump not found; install LLVM and add llvm-objdump to PATH before building"
            )
        if not no_installer:
            if find_inno_setup(which_fn=which_fn) is None:
                raise ReleaseError(
                    f"Inno Setup (ISCC.exe) not found; install {INNO_URL} (SHA-256 {INNO_SHA256}) or pass --no-installer"
                )
            if (which_fn("npm.cmd") or which_fn("npm")) is None:
                raise ReleaseError("npm not found on PATH; install Node.js or pass --no-installer")
        if not no_linux:
            for tool in ("dist", "wsl"):
                if which_fn(tool) is None:
                    raise ReleaseError(f"{tool} not found on PATH; install it or pass --no-linux")
            _run(_wsl_cmd(_WSL_PREAMBLE + "command -v dist cargo >/dev/null"), runner=runner)
    if not skip_publish:
        for tool in ("glab", "gh"):
            if which_fn(tool) is None:
                raise ReleaseError(f"{tool} not found on PATH; install it or pass --skip-publish")
    if not no_plugins:
        local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
        for name in PREBUILT_PLUGIN_PINS:
            source = local_app_data / "footnote" / "plugins" / Path(name).stem / name
            if source.is_file():
                _check_pin(source, name)
            elif not allow_missing_plugins:
                raise ReleaseError(f"{source} is missing (pass --allow-missing-plugins to release without it)")


def build_linux_plugins(
    root: Path,
    out_dir: Path,
    *,
    dry_run: bool = False,
    allow_missing_plugins: bool = False,
    which_fn: Callable[[str], str | None] = shutil.which,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> list[Path]:
    """Build Linux x86_64 `gguf-runtime` and `lang-cpp` plugins inside WSL and copy stripped `.so` files to `out_dir`."""
    if dry_run:
        print(f"[dry-run] build Linux plugins (gguf-runtime, lang-cpp) via WSL into {out_dir}")
        return []
    if which_fn("wsl") is None and which_fn("wsl.exe") is None:
        msg = "wsl not found on PATH; cannot build Linux plugins"
        if allow_missing_plugins:
            print(f"warning: {msg} (--allow-missing-plugins)", file=sys.stderr)
            return []
        raise ReleaseError(msg)

    wsl_root = _win_to_wsl_path(root)
    wsl_out = _win_to_wsl_path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    # Use a fixed /tmp target dir cleaned via trap so Windows MAX_PATH and NTFS overhead stay out of the CMake build.
    script = (
        _WSL_PREAMBLE +
        "tmp=/tmp/footnote-release-linux; "
        'trap "rm -rf $tmp" EXIT; '
        'rm -rf "$tmp" && mkdir -p "$tmp/release/build/deps"; '
        f"cd {shlex.quote(wsl_root)}; "
        f"out_dir={shlex.quote(wsl_out)}; "
        'CARGO_TARGET_DIR="$tmp" cargo build --release --locked --manifest-path crates/gguf-runtime/Cargo.toml; '
        'out="$(find "$tmp/release/build" -maxdepth 4 -type d -path "*/out" -exec test -d {}/backends \\; -print -quit)"; '
        'test -n "$out" || { echo "missing gguf-runtime out/backends" >&2; exit 1; }; '
        'cp -L "$tmp/release/libfootnote_gguf.so" "$out/lib/libggml-base.so" "$out/lib/libggml.so" "$out/lib/libllama.so" "$out_dir/"; '
        'cp -L "$out"/backends/libggml-cpu-*.so "$out_dir/"; '
        'dyn="$(readelf -d "$out_dir/libfootnote_gguf.so")"; '
        'if grep -q "libllama-common" <<<"$dyn"; then '
        'echo "unexpected libllama-common NEEDED in libfootnote_gguf.so" >&2; exit 1; fi; '
        'strip --strip-unneeded "$out_dir"/libfootnote_gguf.so "$out_dir"/libggml*.so "$out_dir"/libllama.so; '
        'CARGO_TARGET_DIR="$tmp" cargo build --release --locked --manifest-path crates/lang-cpp/Cargo.toml; '
        'cp -L "$tmp/release/libfootnote_lang_cpp.so" "$out_dir/footnote-lang-cpp-x86_64-unknown-linux-gnu.so"; '
        'strip --strip-unneeded "$out_dir/footnote-lang-cpp-x86_64-unknown-linux-gnu.so"'
    )
    try:
        _run(_wsl_cmd(script), cwd=root, runner=runner)
    except ReleaseError as err:
        if not allow_missing_plugins:
            raise ReleaseError(
                f"Linux plugin build via WSL failed (pass --allow-missing-plugins to override): {err}"
            ) from err
        print(f"warning: optional Linux plugin build skipped/failed: {err}", file=sys.stderr)
        return []

    produced: list[Path] = []
    for name in ("libfootnote_gguf.so", "libllama.so", "libggml.so", "libggml-base.so", "footnote-lang-cpp-x86_64-unknown-linux-gnu.so"):
        candidate = out_dir / name
        if candidate.is_file():
            produced.append(candidate)
    produced.extend(sorted(p for p in out_dir.glob("libggml-cpu-*.so") if p.is_file()))
    return produced


def build_artifacts(
    root: Path,
    version: str,
    out_dir: Path,
    *,
    dry_run: bool,
    allow_missing_plugins: bool = False,
    smoke_test: bool = False,
    install_local_after: bool = False,
    linux_release: bool = False,
    allow_no_installer: bool = False,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    which_fn: Callable[[str], str | None] = shutil.which,
) -> list[Path]:
    """Build Windows release engine, optional gguf-runtime, launcher/installer and, with `linux_release`, the Linux
    plugins, dist's archives and its installers."""
    iscc = find_inno_setup(which_fn=which_fn)
    if iscc is None:
        print(
            "Inno Setup (ISCC.exe) not found on PATH or at "
            r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe."
        )
        print(f"Pinned download URL: {INNO_URL}")
        print(f"Pinned SHA-256:      {INNO_SHA256}")
        if not allow_no_installer and not dry_run:
            raise ReleaseError("Inno Setup (ISCC.exe) is required; pass --no-installer to release without the installer")

    setup_name = f"Footnote-Setup-{version}-x64.exe"
    zip_name = "footnote-x86_64-pc-windows-msvc.zip"

    if dry_run:
        print(f"[dry-run] cargo build --locked --release (in {root})")
        print("[dry-run] gguf-runtime: Ninja when available on Windows (fail-closed unless --allow-missing-plugins)")
        print("[dry-run] lang-cpp: crates/lang-cpp (fail-closed unless --allow-missing-plugins)")
        if iscc is not None:
            print(f"[dry-run] build apps/launcher and run {iscc} installer/footnote.iss -> {out_dir / setup_name}")
            if smoke_test:
                print(f"[dry-run] pwsh -NoProfile -File installer/smoke-test.ps1 -Setup {out_dir / setup_name} -KeepInstalled")
        else:
            print("[dry-run] skip launcher/installer build (ISCC.exe missing)")
        print("[dry-run] verify built engine (llvm-objdump + pinned Vulkan SHA-256 when enabled)")
        if linux_release:
            print(f"[dry-run] build Linux plugins (gguf-runtime, lang-cpp) via WSL into {out_dir}")
            print(f"[dry-run] dist build Linux (WSL) + Windows archives, footnote-installer.sh/.ps1 into {out_dir}")
        if install_local_after:
            print("[dry-run] install built binaries locally without rebuilding")
        return [out_dir / zip_name] + ([out_dir / setup_name] if iscc is not None else [])

    clean_stale_artifacts(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    explicit_target = os.environ.get("CARGO_TARGET_DIR")
    target_dir = Path(explicit_target) if explicit_target else root / "target"
    if not target_dir.is_absolute():
        target_dir = root / target_dir
    release_dir = target_dir / "release"

    built: list[Path] = []
    vulkan_dll: Path | None = None
    gguf_built = False
    gguf_manifest = root / "crates" / "gguf-runtime" / "Cargo.toml"
    if gguf_manifest.is_file():
        has_vulkan = bool(os.environ.get("VULKAN_SDK") or which_fn("glslc"))
        has_ninja = _is_windows() and has_vulkan and bool(which_fn("ninja") or which_fn("ninja.exe"))
        cpu_only_fallback = False
        gguf_target = _gguf_target_dir(root)
        gguf_base_cmd = [
            "cargo",
            "build",
            "--release",
            "--locked",
            "--manifest-path",
            str(gguf_manifest),
        ]
        gguf_cmd = list(gguf_base_cmd)
        gguf_env: dict[str, str] = {"CARGO_TARGET_DIR": str(gguf_target)}
        if has_vulkan:
            gguf_cmd.extend(["--features", "vulkan"])
            if has_ninja:
                gguf_env["CMAKE_GENERATOR"] = "Ninja"
            elif _is_windows():
                gguf_cmd.extend(["-j", "1"])
                gguf_env["CMAKE_BUILD_PARALLEL_LEVEL"] = "1"
        try:
            attempts = GGUF_BUILD_ATTEMPTS if has_ninja else 1
            last_err: ReleaseError | None = None
            for attempt in range(1, attempts + 1):
                try:
                    _cargo(gguf_cmd, root=root, env=gguf_env, runner=runner)
                    last_err = None
                    break
                except ReleaseError as err:
                    last_err = err
                    if attempt < attempts:
                        print(f"warning: gguf-runtime build attempt {attempt} failed; retrying", file=sys.stderr)
            if last_err is not None:
                if not allow_missing_plugins:
                    raise last_err
                if not has_vulkan:
                    raise last_err
                print(
                    f"warning: vulkan gguf-runtime build failed ({last_err}; CARGO_TARGET_DIR={gguf_target}); "
                    "retrying CPU-only (--allow-missing-plugins)",
                    file=sys.stderr,
                )
                cpu_only_fallback = True
                _cargo(gguf_base_cmd, root=root, env=gguf_env, runner=runner)
            gguf_src = next(
                (
                    p
                    for p in (
                        gguf_target / "release" / "footnote_gguf.dll",
                        root / "crates" / "gguf-runtime" / "target" / "release" / "footnote_gguf.dll",
                        release_dir / "footnote_gguf.dll",
                    )
                    if p.is_file()
                ),
                gguf_target / "release" / "footnote_gguf.dll",
            )
            if gguf_src.is_file():
                gguf_dst = out_dir / "footnote-gguf-runtime-x86_64-pc-windows-msvc.dll"
                shutil.copy2(gguf_src, gguf_dst)
                built.append(gguf_dst)
                gguf_direct = _copy_if_exists(gguf_src, out_dir)
                if gguf_direct:
                    built.append(gguf_direct)
                gguf_built = True
            build_roots = list(
                dict.fromkeys(
                    [
                        gguf_target / "release" / "build",
                        root / "crates" / "gguf-runtime" / "target" / "release" / "build",
                        release_dir / "build",
                    ]
                )
            )
            backends_dir, bin_dir, vk_src = _find_gguf_out_dirs(build_roots)
            if vk_src is not None and has_vulkan and not cpu_only_fallback:
                vulkan_dll = _copy_if_exists(vk_src, out_dir)
                if vulkan_dll:
                    built.append(vulkan_dll)
            if bin_dir is not None and bin_dir.is_dir():
                for dll_name in ("llama.dll", "ggml.dll", "ggml-base.dll"):
                    copied_dll = _copy_if_exists(bin_dir / dll_name, out_dir)
                    if copied_dll:
                        built.append(copied_dll)
                        gguf_built = True
            if backends_dir is not None and backends_dir.is_dir():
                for cpu_dll in sorted(backends_dir.glob("ggml-cpu-*.dll")):
                    copied_cpu = _copy_if_exists(cpu_dll, out_dir)
                    if copied_cpu:
                        built.append(copied_cpu)
                        gguf_built = True
        except ReleaseError as err:
            if not allow_missing_plugins:
                raise ReleaseError(
                    f"gguf-runtime build failed (pass --allow-missing-plugins to override): {err}"
                ) from err
            print(f"warning: optional gguf-runtime build skipped/failed: {err}", file=sys.stderr)

    lang_cpp_manifest = root / "crates" / "lang-cpp" / "Cargo.toml"
    if lang_cpp_manifest.is_file():
        lang_cpp_cmd = [
            "cargo",
            "build",
            "--release",
            "--locked",
            "--manifest-path",
            str(lang_cpp_manifest),
        ]
        try:
            _cargo(lang_cpp_cmd, root=root, runner=runner)
            # With CARGO_TARGET_DIR set, the build went there; the crate-local target/ can only hold a stale one.
            lang_cpp_src = release_dir / "footnote_lang_cpp.dll"
            crate_local = root / "crates" / "lang-cpp" / "target" / "release" / "footnote_lang_cpp.dll"
            if not explicit_target and crate_local.is_file():
                lang_cpp_src = crate_local
            if not lang_cpp_src.is_file():
                raise ReleaseError(f"lang-cpp build left no {lang_cpp_src}")
            lang_cpp_dst = out_dir / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll"
            shutil.copy2(lang_cpp_src, lang_cpp_dst)
            built.append(lang_cpp_dst)
        except ReleaseError as err:
            if not allow_missing_plugins:
                raise ReleaseError(
                    f"lang-cpp build failed (pass --allow-missing-plugins to override): {err}"
                ) from err
            print(f"warning: optional lang-cpp build skipped/failed: {err}", file=sys.stderr)

    engine_cmd = ["cargo", "build", "--locked", "--release"]
    engine_env: dict[str, str] = {}
    if vulkan_dll is not None:
        engine_cmd.extend(["--features", "gpu-module"])
        engine_env["FOOTNOTE_PLUGIN_PINNED_SHA256_GPU_VULKAN"] = file_sha256(vulkan_dll)
    elif gguf_built or allow_missing_plugins:
        engine_cmd.extend(["--features", "llama"])
    _cargo(engine_cmd, root=root, env=engine_env, runner=runner)

    engine_exe = release_dir / "footnote.exe"
    if not engine_exe.is_file():
        raise ReleaseError(f"expected release binary not found: {engine_exe}")

    verify_built_engine(engine_exe, vulkan_enabled=(vulkan_dll is not None), which_fn=which_fn, runner=runner)

    zip_path = out_dir / zip_name
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.write(engine_exe, arcname="footnote.exe")
    built.append(zip_path)

    launcher_exe: Path | None = None
    if iscc is not None:
        launcher_dir = root / "apps" / "launcher"
        npm_cmd = which_fn("npm.cmd") or which_fn("npm") or "npm"
        npx_cmd = which_fn("npx.cmd") or which_fn("npx") or "npx"
        if _launcher_needs_npm_ci(launcher_dir):
            _run([npm_cmd, "ci", "--ignore-scripts"], cwd=launcher_dir, runner=runner)
        _run([npx_cmd, "tauri", "build", "--no-bundle"], cwd=launcher_dir, runner=runner)
        launcher_exe = find_launcher_exe(root, target_dir)
        if launcher_exe is None:
            raise ReleaseError(
                f"expected launcher binary not found under {target_dir / 'release'} "
                f"or {launcher_dir / 'src-tauri' / 'target' / 'release'}"
            )

        with tempfile.TemporaryDirectory(prefix="footnote-vcrt-") as tmp_rt:
            rt_dir = Path(tmp_rt)
            collect_vcrt_dlls(rt_dir)
            _run(
                [
                    str(iscc),
                    "/Q",
                    f"/DAppVersion={version}",
                    f"/DEngine={engine_exe}",
                    f"/DLauncher={launcher_exe}",
                    f"/DRuntimeDir={rt_dir}",
                    f"/DOutDir={out_dir.resolve()}",
                    str(root / "installer" / "footnote.iss"),
                ],
                cwd=root / "installer",
                runner=runner,
            )
        setup_path = out_dir / setup_name
        if not setup_path.is_file():
            raise ReleaseError(f"expected installer not found: {setup_path}")
        built.append(setup_path)
        if smoke_test:
            pwsh_cmd = which_fn("pwsh") or which_fn("pwsh.exe") or "pwsh"
            _run(
                [
                    pwsh_cmd,
                    "-NoProfile",
                    "-File",
                    str(root / "installer" / "smoke-test.ps1"),
                    "-Setup",
                    str(setup_path),
                    "-KeepInstalled",
                ],
                cwd=root,
                runner=runner,
            )

    if linux_release:
        built.extend(
            build_linux_plugins(
                root,
                out_dir,
                dry_run=dry_run,
                allow_missing_plugins=allow_missing_plugins,
                which_fn=which_fn,
                runner=runner,
            )
        )
        for path in build_dist_artifacts(root, version, out_dir, target_dir=target_dir, runner=runner):
            if path not in built:
                built.append(path)

    if install_local_after:
        install_built_locally(
            root,
            engine_exe,
            launcher_exe,
            expect_gpu_module=(vulkan_dll is not None),
        )

    return built


def _collect_release_files(out_dir: Path) -> list[Path]:
    if not out_dir.is_dir():
        raise ReleaseError(f"output directory does not exist: {out_dir}")
    files = [
        p
        for p in sorted(out_dir.iterdir())
        if p.is_file()
        and not p.name.endswith((".sha256", ".sig"))
        and p.name not in ("sha256.sum", "plugins-manifest.json", BUILD_MANIFEST)
    ]
    if not files:
        raise ReleaseError(f"no release artifacts found in {out_dir}")
    return files


def _artifact_hashes(out_dir: Path) -> dict[str, str]:
    try:
        return {p.name: file_sha256(p) for p in _collect_release_files(out_dir)}
    except ReleaseError:
        return {}


def head_commit(root: Path = ROOT, runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run) -> str:
    return _run(["git", "rev-parse", "HEAD"], cwd=root, capture=True, runner=runner).stdout.strip()


def write_build_manifest(out_dir: Path, version: str, commit: str) -> Path:
    """Record what this build produced, so `--skip-build` and `--resume` sign those files and no others."""
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / BUILD_MANIFEST
    data = {"version": version, "commit": commit, "files": _artifact_hashes(out_dir)}
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8", newline="\n")
    return path


def verify_build_manifest(out_dir: Path, version: str, commit: str) -> None:
    path = out_dir / BUILD_MANIFEST
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        recorded = dict(data["files"])
        built_version, built_commit = data["version"], data["commit"]
    except (OSError, ValueError, KeyError, TypeError) as err:
        raise ReleaseError(f"no usable build manifest {path}: {err}") from err
    if built_version != version:
        raise ReleaseError(f"build manifest is for version {built_version}, not {version}")
    if not commit or built_commit != commit:
        raise ReleaseError(f"build manifest is for commit {built_commit}, not {commit or 'unknown'}")
    actual = _artifact_hashes(out_dir)
    changed = sorted(n for n in set(actual) | set(recorded) if actual.get(n) != recorded.get(n))
    if not actual or changed:
        raise ReleaseError(f"artifacts differ from the build manifest: {', '.join(changed) or 'none built'}")


def _plugin_manifest_specs(out_dir: Path) -> list[str]:
    """Build `--plugin id:platform:path` args for plugins present in `out_dir`."""
    specs: list[str] = []
    for plugin_id, filename in (
        ("gpu-vulkan", "ggml-vulkan.dll"),
        ("pdfium", "pdfium.dll"),
        ("onnxruntime", "onnxruntime.dll"),
        ("lang-cpp", "footnote-lang-cpp-x86_64-pc-windows-msvc.dll"),
    ):
        p = out_dir / filename
        if p.is_file():
            specs.extend(["--plugin", f"{plugin_id}:windows-x64:{p}"])
    gguf_files: list[Path] = []
    for name in ("footnote_gguf.dll", "llama.dll", "ggml.dll", "ggml-base.dll"):
        p = out_dir / name
        if p.is_file():
            gguf_files.append(p)
    gguf_files.extend(sorted(out_dir.glob("ggml-cpu-*.dll")))
    for p in gguf_files:
        specs.extend(["--plugin", f"gguf-runtime:windows-x64:{p}"])
    linux_cpp = out_dir / "footnote-lang-cpp-x86_64-unknown-linux-gnu.so"
    if linux_cpp.is_file():
        specs.extend(["--plugin", f"lang-cpp:linux-x64:{linux_cpp}"])
    linux_gguf: list[Path] = []
    for name in ("libfootnote_gguf.so", "libllama.so", "libggml.so", "libggml-base.so"):
        p = out_dir / name
        if p.is_file():
            linux_gguf.append(p)
    linux_gguf.extend(sorted(out_dir.glob("libggml-cpu-*.so")))
    for p in linux_gguf:
        specs.extend(["--plugin", f"gguf-runtime:linux-x64:{p}"])
    return specs


def _gguf_runtime_dlls(out_dir: Path) -> list[Path]:
    """Return packaged GGUF runtime DLLs present in `out_dir`, deduplicated."""
    candidates = [out_dir / "footnote_gguf.dll", *sorted(out_dir.glob("footnote-gguf-runtime-*.dll"))]
    seen: set[Path] = set()
    dlls: list[Path] = []
    for path in candidates:
        if path.is_file() and path not in seen:
            seen.add(path)
            dlls.append(path)
    return dlls


def probe_gguf_engine_version(
    dll_path: Path,
    dep_dir: Path,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> str:
    """Read `footnote_gguf_engine_version()` in a short-lived subprocess so Windows does not lock the DLL."""
    proc = _run(
        [sys.executable, "-c", _GGUF_VERSION_PROBE_CODE, str(dll_path.resolve()), str(dep_dir.resolve())],
        cwd=dep_dir,
        capture=True,
        check=False,
        runner=runner,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        suffix = f": {detail}" if detail else ""
        raise ReleaseError(
            f"failed probing footnote_gguf_engine_version() in {dll_path.name} "
            f"(exit {proc.returncode}){suffix}"
        )
    return proc.stdout.strip()


def verify_gguf_runtime_versions(
    out_dir: Path,
    expected_version: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    probe_fn: Callable[[Path, Path], str] | None = None,
) -> list[tuple[Path, str]]:
    """Verify every packaged GGUF runtime DLL exports `expected_version` (and never `0.0.0`)."""
    expected = normalize_version(expected_version)
    dlls = _gguf_runtime_dlls(out_dir)
    if not dlls:
        return []
    prober = probe_fn or (lambda dll, deps: probe_gguf_engine_version(dll, deps, runner=runner))
    verified: list[tuple[Path, str]] = []
    for dll in dlls:
        actual = prober(dll, out_dir).strip()
        if actual == "0.0.0":
            raise ReleaseError(
                f"GGUF runtime {dll.name} reports stale engine version 0.0.0 "
                f"(expected {expected}); rebuild crates/gguf-runtime cleanly before releasing"
            )
        if actual != expected:
            raise ReleaseError(
                f"GGUF runtime {dll.name} engine version mismatch: got {actual!r}, expected {expected!r}"
            )
        verified.append((dll, actual))
    return verified


def _sig_is_reusable_v2(
    sign_script: Path,
    version: str,
    artifact: Path,
    *,
    root: Path,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> bool:
    """Return True if `<artifact>.sig` is a valid footnote-sig-v2 signature for `artifact` and `version`."""
    sig_path = artifact.with_name(artifact.name + ".sig")
    if not sig_path.is_file():
        return False
    try:
        first_line = sig_path.read_bytes().splitlines()[0]
    except (OSError, IndexError):
        return False
    if first_line != b"footnote-sig-v2":
        return False
    proc = _run(
        [
            sys.executable,
            str(sign_script),
            "--verify",
            "--pubkey",
            RELEASE_PUBLIC_KEY,
            "--version",
            version,
            "--file",
            str(artifact),
        ],
        cwd=root,
        capture=True,
        check=False,
        runner=runner,
    )
    return proc.returncode == 0


def package_and_sign(
    root: Path,
    version: str,
    out_dir: Path,
    key_file: Path,
    *,
    dry_run: bool,
    resume: bool = False,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    gguf_probe_fn: Callable[[Path, Path], str] | None = None,
) -> list[Path]:
    """Generate .sha256 checksums, sign artifacts, and verify with the pinned pubkey."""
    resolved_key = key_file.expanduser()
    sign_script = root / "scripts" / "sign_release.py"

    if dry_run:
        sample = out_dir / f"Footnote-Setup-{version}-x64.exe"
        print(f"[dry-run] verify packaged GGUF runtime DLLs export engine version {version}")
        print(
            f"[dry-run] {sys.executable} {sign_script} "
            f"--key-file {resolved_key} --version {version} --file {sample}"
        )
        print(
            f"[dry-run] {sys.executable} {sign_script} "
            f"--verify --pubkey {RELEASE_PUBLIC_KEY} --version {version} --file {sample}"
        )
        return []

    files = _collect_release_files(out_dir)
    verify_gguf_runtime_versions(out_dir, version, runner=runner, probe_fn=gguf_probe_fn)
    all_assets: list[Path] = []
    sum_lines: list[str] = []
    for artifact in files:
        all_assets.append(artifact)
        all_assets.append(write_sha256_file(artifact))
        sum_lines.append(f"{file_sha256(artifact)} *{artifact.name}")

    sum_path = out_dir / "sha256.sum"
    sum_path.write_text("\n".join(sum_lines) + "\n", encoding="ascii", newline="\n")
    all_assets.append(sum_path)

    to_sign = list(files)
    plugin_specs = _plugin_manifest_specs(out_dir)
    if plugin_specs:
        manifest_script = root / "scripts" / "plugins_manifest.py"
        manifest_path = out_dir / "plugins-manifest.json"
        _run(
            [sys.executable, str(manifest_script), "--version", version, "--out", str(manifest_path), *plugin_specs],
            cwd=root,
            runner=runner,
        )
        all_assets.append(manifest_path)
        to_sign.append(manifest_path)

    need_sign = (
        [
            artifact
            for artifact in to_sign
            if not _sig_is_reusable_v2(sign_script, version, artifact, root=root, runner=runner)
        ]
        if resume
        else list(to_sign)
    )
    if need_sign:
        file_args: list[str] = []
        for artifact in need_sign:
            file_args.extend(["--file", str(artifact)])
        _run(
            [sys.executable, str(sign_script), "--key-file", str(resolved_key), "--version", version, *file_args],
            cwd=root,
            runner=runner,
        )
        _run(
            [
                sys.executable,
                str(sign_script),
                "--verify",
                "--pubkey",
                RELEASE_PUBLIC_KEY,
                "--version",
                version,
                *file_args,
            ],
            cwd=root,
            runner=runner,
        )

    for artifact in to_sign:
        sig_path = artifact.with_name(artifact.name + ".sig")
        if not sig_path.is_file():
            raise ReleaseError(f"missing signature after signing: {sig_path}")
        all_assets.append(sig_path)

    return all_assets


def _gitlab_release_links(
    root: Path,
    tag: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> list[dict[str, object]]:
    proc = _run(
        ["glab", "api", f"projects/{GITLAB_PROJECT_PATH}/releases/{tag}"],
        cwd=root,
        capture=True,
        runner=runner,
    )
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError as err:
        raise ReleaseError(f"invalid JSON from GitLab release API for {tag}: {err}") from err
    if not isinstance(data, dict):
        raise ReleaseError(f"unexpected GitLab release payload for {tag}: expected JSON object")
    assets_obj = data.get("assets", {})
    if not isinstance(assets_obj, dict):
        raise ReleaseError(f"unexpected GitLab release assets payload for {tag}")
    links = assets_obj.get("links", [])
    if not isinstance(links, list):
        raise ReleaseError(f"unexpected GitLab release links payload for {tag}")
    return links


def _api_json(
    root: Path,
    endpoint: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]],
) -> object:
    proc = _run(["glab", "api", endpoint], cwd=root, capture=True, runner=runner)
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError as err:
        raise ReleaseError(f"invalid JSON from GitLab API {endpoint}: {err}") from err


def _gitlab_package_digests(
    root: Path,
    version: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> dict[str, str]:
    """File name -> SHA-256 GitLab recorded in `packages/generic/footnote/<version>`; the newest upload wins."""
    base = f"projects/{GITLAB_PROJECT_ID}/packages"
    found = _api_json(
        root, f"{base}?package_type=generic&package_name=footnote&package_version={version}", runner=runner
    )
    newest: dict[str, tuple[int, str]] = {}
    for package in found if isinstance(found, list) else []:
        if package.get("name") != "footnote" or package.get("version") != version:
            continue
        for page in range(1, 21):
            rows = _api_json(root, f"{base}/{package['id']}/package_files?per_page=100&page={page}", runner=runner)
            if not isinstance(rows, list) or not rows:
                break
            for row in rows:
                name, file_id = str(row.get("file_name")), int(row.get("id", 0))
                if name not in newest or file_id >= newest[name][0]:
                    newest[name] = (file_id, str(row.get("file_sha256") or "").lower())
    return {name: digest for name, (_, digest) in newest.items()}


def _put_package_file(
    root: Path,
    version: str,
    path: Path,
    name: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]],
) -> subprocess.CompletedProcess[str]:
    return _run(
        [
            "glab", "api", "--method", "PUT",
            f"projects/{GITLAB_PROJECT_ID}/packages/generic/footnote/{version}/{name}",
            "--header", "Content-Type: application/octet-stream",
            "--input", str(path.resolve()),
        ],
        cwd=root,
        capture=True,
        check=False,
        runner=runner,
    )


def claim_publisher(
    root: Path,
    tag: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> None:
    """Refuse to publish a tag that CI publishes or published, and mark it as published from this machine."""
    version = tag.removeprefix("v")
    pipelines = _api_json(root, f"projects/{GITLAB_PROJECT_ID}/pipelines?ref={tag}&per_page=100", runner=runner)
    active = [
        str(p.get("id"))
        for p in (pipelines if isinstance(pipelines, list) else [])
        if p.get("status") not in ("failed", "canceled", "skipped")
    ]
    if active:
        raise ReleaseError(f"CI pipeline(s) {', '.join(active)} already handle {tag}: cancel them or let CI publish")
    proc = _run(
        ["glab", "api", f"projects/{GITLAB_PROJECT_ID}/packages/generic/footnote/{version}/{PUBLISHER_FILE}"],
        cwd=root,
        capture=True,
        check=False,
        runner=runner,
    )
    if proc.returncode == 0:
        owner = proc.stdout.strip()
        if owner != "local":
            raise ReleaseError(f"{tag} already has another publisher ({owner!r}); not publishing over it")
        return
    if "404" not in f"{proc.stdout}{proc.stderr}":
        raise ReleaseError(f"cannot read the publisher of {tag}: {(proc.stderr or proc.stdout).strip()}")
    with tempfile.TemporaryDirectory(prefix="footnote-publisher-") as tmp:
        marker = Path(tmp) / PUBLISHER_FILE
        marker.write_text("local\n", encoding="ascii", newline="\n")
        put = _put_package_file(root, version, marker, PUBLISHER_FILE, runner=runner)
    if put.returncode != 0:
        raise ReleaseError(f"cannot claim {tag}: {(put.stderr or put.stdout).strip()}")


def _gitlab_asset_link(version: str, name: str) -> dict[str, str]:
    kind = "other" if name.endswith((".sha256", ".sig", ".sum", ".json")) else "package"
    return {
        "name": name,
        "url": f"{GENERIC_PACKAGE_URL}/{version}/{name}",
        "direct_asset_path": f"/{name}",
        "link_type": kind,
    }


def _publish_gitlab_release(
    root: Path,
    tag: str,
    assets: Sequence[Path],
    notes_file: Path,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    sleep_fn: Callable[[float], None] = time.sleep,
    max_attempts: int = GITLAB_UPLOAD_ATTEMPTS,
    max_workers: int = GITLAB_UPLOAD_WORKERS,
) -> None:
    """Upload and verify all generic package files first, then create the GitLab release with all asset links
    in one request (matching `.gitlab-ci.yml`). On an already-existing release, refuse to overwrite non-signature
    assets with a different SHA-256 and repair any missing links."""
    version = tag.removeprefix("v")
    encoded_tag = urllib.parse.quote(tag, safe="")
    view = _run(
        ["glab", "api", f"projects/{GITLAB_PROJECT_ID}/releases/{encoded_tag}"],
        cwd=root,
        capture=True,
        check=False,
        runner=runner,
    )
    if view.returncode == 0:
        release_exists = True
    elif "404" in f"{view.stdout}{view.stderr}":
        release_exists = False
    else:
        raise ReleaseError(
            f"cannot check whether GitLab release {tag} already exists: "
            f"{(view.stderr or view.stdout).strip()}"
        )

    def names_of(links: list[dict[str, object]]) -> set[str]:
        return {str(link.get("name")) for link in links if isinstance(link, dict)}

    remote = _gitlab_package_digests(root, version, runner=runner)
    if release_exists:
        for asset in assets:
            name = asset.name
            if name.endswith(".sig") or name not in remote:
                continue
            local_digest = file_sha256(asset)
            if remote[name] != local_digest:
                raise ReleaseError(
                    f"refusing to overwrite already-published asset {name} for GitLab release {tag}: "
                    f"remote sha256 {remote[name]} != local {local_digest}"
                )

    def attempt_until(what: str, send: Callable[[], subprocess.CompletedProcess[str]], done: Callable[[], bool]) -> None:
        for attempt in range(1, max_attempts + 1):
            proc = send()
            if proc.returncode == 0:
                return
            try:
                if done():
                    return
            except ReleaseError:
                pass
            if attempt == max_attempts:
                detail = (proc.stderr or proc.stdout or "").strip()
                raise ReleaseError(
                    f"failed {what} for GitLab release {tag} after {max_attempts} attempts "
                    f"(exit {proc.returncode}): {detail}"
                )
            sleep_fn(2 * attempt)

    def upload_one(asset: Path) -> None:
        name = asset.name
        digest = file_sha256(asset)
        if remote.get(name) != digest:
            attempt_until(
                f"uploading {name}",
                lambda: _put_package_file(root, version, asset, name, runner=runner),
                lambda: _gitlab_package_digests(root, version, runner=runner).get(name) == digest,
            )

    if assets:
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, min(max_workers, len(assets)))) as pool:
            for fut in concurrent.futures.as_completed([pool.submit(upload_one, asset) for asset in assets]):
                fut.result()

        remote = _gitlab_package_digests(root, version, runner=runner)
        wrong = sorted(a.name for a in assets if remote.get(a.name) != file_sha256(a))
        if wrong:
            raise ReleaseError(f"GitLab package {version} digest mismatch: {wrong}")

    if not release_exists:
        payload = {
            "tag_name": tag,
            "name": tag,
            "description": notes_file.read_text(encoding="utf-8"),
            "assets": {"links": [_gitlab_asset_link(version, asset.name) for asset in assets]},
        }
        with tempfile.TemporaryDirectory(prefix="footnote-gitlab-release-") as tmp:
            payload_file = Path(tmp) / "release.json"
            payload_file.write_text(json.dumps(payload), encoding="utf-8", newline="\n")
            attempt_until(
                "creating release",
                lambda: _run(
                    [
                        "glab",
                        "api",
                        "--method",
                        "POST",
                        f"projects/{GITLAB_PROJECT_ID}/releases",
                        "--header",
                        "Content-Type: application/json",
                        "--input",
                        str(payload_file),
                    ],
                    cwd=root,
                    capture=True,
                    check=False,
                    runner=runner,
                ),
                lambda: _run(["glab", "release", "view", tag], cwd=root, capture=True, check=False, runner=runner).returncode
                == 0,
            )
    elif assets:
        linked = names_of(_gitlab_release_links(root, tag, runner=runner))

        def link_one(asset: Path) -> None:
            name = asset.name
            if name in linked:
                return
            link = _gitlab_asset_link(version, name)
            link_cmd = [
                "glab", "api", "--method", "POST",
                f"projects/{GITLAB_PROJECT_ID}/releases/{tag}/assets/links",
                "-f", f"name={link['name']}",
                "-f", f"url={link['url']}",
                "-f", f"direct_asset_path={link['direct_asset_path']}",
                "-f", f"link_type={link['link_type']}",
            ]
            attempt_until(
                f"linking {name}",
                lambda: _run(link_cmd, cwd=root, capture=True, check=False, runner=runner),
                lambda: name in names_of(_gitlab_release_links(root, tag, runner=runner)),
            )

        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, min(max_workers, len(assets)))) as pool:
            for fut in concurrent.futures.as_completed([pool.submit(link_one, asset) for asset in assets]):
                fut.result()

    if not assets:
        return

    links = _gitlab_release_links(root, tag, runner=runner)
    expected = {asset.name for asset in assets}
    names = [link.get("name") for link in links if isinstance(link, dict)]
    if len(names) != len(expected) or set(names) != expected:
        missing_names = sorted(expected - set(names))
        extra = sorted(n for n in set(names) - expected if isinstance(n, str))
        raise ReleaseError(
            f"GitLab release {tag} asset mismatch: count={len(names)}, expected={len(expected)}, "
            f"missing={missing_names}, extra={extra}"
        )
    prefix = f"{GITLAB_PROJECT_URL}/-/releases/{tag}/downloads/"
    for link in links:
        if not isinstance(link, dict):
            raise ReleaseError(f"unexpected GitLab release link entry for {tag}")
        name = link["name"]
        for key, expected_url in (
            ("url", f"{GENERIC_PACKAGE_URL}/{version}/{name}"),
            ("direct_asset_url", f"{prefix}{name}"),
        ):
            actual = link.get(key, "")
            if actual != expected_url:
                raise ReleaseError(
                    f"GitLab release {tag} {key} mismatch for {name}: {actual!r} != {expected_url!r}"
                )


def _parse_github_release(stdout: str, tag: str) -> tuple[dict[str, dict], bool]:
    try:
        data = json.loads(stdout)
    except json.JSONDecodeError as err:
        raise ReleaseError(f"invalid JSON from GitHub release view for {tag}: {err}") from err
    if not isinstance(data, dict):
        raise ReleaseError(f"unexpected GitHub release payload for {tag}: expected JSON object")
    assets = data.get("assets", [])
    if not isinstance(assets, list):
        raise ReleaseError(f"unexpected GitHub release assets payload for {tag}")
    by_name = {a["name"]: a for a in assets if isinstance(a, dict) and isinstance(a.get("name"), str)}
    return by_name, bool(data.get("isDraft", False))


def _github_release_assets(
    root: Path,
    tag: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> dict[str, dict]:
    proc = _run(
        ["gh", "release", "view", tag, "--repo", GITHUB_REPO, "--json", "assets"],
        cwd=root,
        capture=True,
        runner=runner,
    )
    return _parse_github_release(proc.stdout, tag)[0]


_GH_NOT_FOUND_RE = re.compile(
    r"\brelease not found\b|\bhttp\s+404\b|\"status\"\s*:\s*\"?404\"?(?=\s*[,}\n]|$)"
)


def _is_github_release_not_found(combined_lower: str) -> bool:
    return bool(_GH_NOT_FOUND_RE.search(combined_lower))


def _publish_github_release(
    root: Path,
    tag: str,
    assets: Sequence[Path],
    gh_notes_file: Path,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    sleep_fn: Callable[[float], None] = time.sleep,
    batch_size: int = GITHUB_UPLOAD_BATCH_SIZE,
    max_attempts: int = GITHUB_UPLOAD_ATTEMPTS,
) -> None:
    view = _run(
        ["gh", "release", "view", tag, "--repo", GITHUB_REPO, "--json", "assets,isDraft"],
        cwd=root,
        capture=True,
        check=False,
        runner=runner,
    )
    created_draft = False
    is_draft = False
    if view.returncode != 0:
        detail = (view.stderr or view.stdout or "").strip()
        combined = f"{view.stderr or ''}\n{view.stdout or ''}".lower()
        if not _is_github_release_not_found(combined):
            suffix = f": {detail}" if detail else ""
            raise ReleaseError(
                f"failed to inspect GitHub release {tag} on {GITHUB_REPO} (exit {view.returncode}){suffix}"
            )
        _run(
            [
                "gh",
                "release",
                "create",
                tag,
                "--draft",
                "--repo",
                GITHUB_REPO,
                "--title",
                tag,
                "--notes-file",
                str(gh_notes_file),
            ],
            cwd=root,
            runner=runner,
        )
        present: dict[str, dict] = {}
        created_draft = True
    else:
        present, is_draft = _parse_github_release(view.stdout, tag)

    missing = []
    for asset in assets:
        remote = present.get(asset.name)
        digest = str(remote.get("digest") or "") if remote else ""
        if (
            remote is None
            or remote.get("state") != "uploaded"
            or remote.get("size") != asset.stat().st_size
            or (digest.startswith("sha256:") and digest[7:] != file_sha256(asset))
        ):
            if remote is not None and not is_draft and not asset.name.endswith(".sig"):
                raise ReleaseError(
                    f"GitHub release {tag} on {GITHUB_REPO} is already published and asset "
                    f"{asset.name} differs (state/size/digest); refusing to overwrite"
                )
            missing.append(asset)
    if created_draft or is_draft:
        batches = [(missing[start : start + batch_size], True) for start in range(0, len(missing), batch_size)]
    else:
        replace_sigs = [asset for asset in missing if asset.name.endswith(".sig") and asset.name in present]
        new_assets = [asset for asset in missing if asset not in replace_sigs]
        batches = [(new_assets[start : start + batch_size], False) for start in range(0, len(new_assets), batch_size)]
        batches += [(replace_sigs[start : start + batch_size], True) for start in range(0, len(replace_sigs), batch_size)]
    for batch, clobber in batches:
        remaining = list(batch)
        for attempt in range(1, max_attempts + 1):
            upload_cmd = [
                "gh",
                "release",
                "upload",
                tag,
                "--repo",
                GITHUB_REPO,
                *(["--clobber"] if clobber else []),
                *[str(asset) for asset in remaining],
            ]
            proc = _run(
                upload_cmd,
                cwd=root,
                capture=True,
                check=False,
                runner=runner,
            )
            if proc.returncode == 0:
                break
            if attempt == max_attempts:
                remaining_names = [asset.name for asset in remaining]
                detail = (proc.stderr or proc.stdout or "").strip()
                suffix = f": {detail}" if detail else ""
                raise ReleaseError(
                    f"failed uploading GitHub batch {remaining_names} to {GITHUB_REPO} {tag} after {max_attempts} attempts "
                    f"(exit {proc.returncode}){suffix}"
                )
            if not created_draft and not is_draft:
                refreshed = _github_release_assets(root, tag, runner=runner)
                next_remaining: list[Path] = []
                for asset in remaining:
                    remote = refreshed.get(asset.name)
                    if remote is None:
                        next_remaining.append(asset)
                        continue
                    digest = str(remote.get("digest") or "")
                    if (
                        remote.get("state") != "uploaded"
                        or remote.get("size") != asset.stat().st_size
                        or not digest.startswith("sha256:")
                        or digest[7:] != file_sha256(asset)
                    ):
                        if clobber:
                            next_remaining.append(asset)
                            continue
                        raise ReleaseError(
                            f"GitHub release {tag} on {GITHUB_REPO} asset {asset.name} appeared during failed upload "
                            f"with invalid state/size/digest; refusing to overwrite"
                        )
                if not next_remaining:
                    break
                remaining = next_remaining
            sleep_fn(2 * attempt)

    if assets:
        final = _github_release_assets(root, tag, runner=runner)
        final_assets = set(final)
        expected = {asset.name for asset in assets}
        if not expected.issubset(final_assets) or final_assets != expected:
            raise ReleaseError(
                f"GitHub release {tag} on {GITHUB_REPO} asset mismatch: count={len(final_assets)}, "
                f"missing={sorted(expected - final_assets)}, extra={sorted(final_assets - expected)}"
            )
        for asset in assets:
            digest = str(final[asset.name].get("digest") or "")
            if not digest.startswith("sha256:") or digest[7:] != file_sha256(asset):
                raise ReleaseError(
                    f"GitHub release {tag} missing or mismatched digest for {asset.name}: {digest!r}"
                )

    if created_draft or is_draft:
        _run(
            ["gh", "release", "edit", tag, "--repo", GITHUB_REPO, "--draft=false", "--latest"],
            cwd=root,
            runner=runner,
        )


def publish_release(
    root: Path,
    version: str,
    assets: Sequence[Path],
    notes: str,
    *,
    dry_run: bool,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> None:
    """Publish wiki, GitLab release via glab (parallel uploads), and atomic draft-first GitHub mirror release."""
    tag = f"v{version}"
    if dry_run:
        print(f"[dry-run] WIKI_REMOTE={WIKI_REMOTE} bash scripts/publish_wiki.sh {tag}")
        print(
            f"[dry-run] glab release create/upload {tag} --name {tag} "
            f"({len(assets)} assets, {GITLAB_UPLOAD_WORKERS} workers)"
        )
        print(
            f"[dry-run] gh release create --draft / upload / edit --draft=false --latest {tag} "
            f"--repo {GITHUB_REPO} ({len(assets)} assets, batches of {GITHUB_UPLOAD_BATCH_SIZE})"
        )
        return

    claim_publisher(root, tag, runner=runner)
    _run(
        [find_git_bash(), "scripts/publish_wiki.sh", tag],
        cwd=root,
        env={"WIKI_REMOTE": WIKI_REMOTE},
        runner=runner,
    )

    with tempfile.TemporaryDirectory(prefix="footnote-release-notes-") as tmp:
        notes_file = Path(tmp) / "notes.md"
        notes_file.write_text(notes, encoding="utf-8", newline="\n")
        _publish_gitlab_release(root, tag, assets, notes_file, runner=runner, sleep_fn=sleep_fn)

        gh_notes_file = Path(tmp) / "gh-notes.md"
        mirror_header = (
            f"Footnote is developed on GitLab: {GITLAB_PROJECT_URL}. "
            "This GitHub repository is a read-only mirror; open issues and merge requests on GitLab.\n\n"
        )
        gh_notes_file.write_text(mirror_header + notes, encoding="utf-8", newline="\n")
        _publish_github_release(root, tag, assets, gh_notes_file, runner=runner, sleep_fn=sleep_fn)


def run_post_release_hook(
    hook: Path,
    version: str,
    out_dir: Path,
    *,
    dry_run: bool = False,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> None:
    """Run an optional caller-supplied script after publishing a release.

    Passes `FOOTNOTE_RELEASE_VERSION`, `FOOTNOTE_RELEASE_TAG`, and `FOOTNOTE_RELEASE_OUT_DIR`
    in the hook environment so external plugin repos stay decoupled from Footnote.
    """
    hook_path = hook.expanduser().resolve()
    if not hook_path.is_file():
        raise ReleaseError(f"--post-release-hook file not found: {hook_path}")
    cmd = [sys.executable, str(hook_path)] if hook_path.suffix == ".py" else [str(hook_path)]
    if dry_run:
        print(f"would run post-release hook: {' '.join(cmd)} (FOOTNOTE_RELEASE_TAG=v{version})")
        return
    env = dict(os.environ)
    env["FOOTNOTE_RELEASE_VERSION"] = version
    env["FOOTNOTE_RELEASE_TAG"] = f"v{version}"
    env["FOOTNOTE_RELEASE_OUT_DIR"] = str(out_dir)
    res = runner(cmd, env=env, check=False)
    if res.returncode != 0:
        raise ReleaseError(f"post-release hook failed (exit {res.returncode}): {hook_path}")


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--version",
        help="Release version (X.Y.Z or vX.Y.Z; defaults to Cargo.toml workspace version)",
    )
    parser.add_argument(
        "--key-file",
        type=Path,
        default=DEFAULT_KEY_FILE,
        help=f"Path to Ed25519 signing key hex file (default: {DEFAULT_KEY_FILE})",
    )
    parser.add_argument("--dry-run", action="store_true", help="Validate and print steps without building or publishing")
    parser.add_argument(
        "--skip-build",
        action="store_true",
        help=f"Package existing artifacts; they must match {BUILD_MANIFEST} (version, commit, SHA-256)",
    )
    parser.add_argument("--resume", action="store_true", help="Reuse the artifacts of a matching build instead of rebuilding")
    parser.add_argument("--no-installer", action="store_true", help="Release without the Inno Setup installer")
    parser.add_argument(
        "--no-linux", action="store_true", help="Release without Linux archives, .so plugins and footnote-installer.sh/.ps1"
    )
    parser.add_argument("--check-tools", action="store_true", help="Only check the tools and pinned DLLs a release needs")
    parser.add_argument("--no-plugins", action="store_true", help="Skip collecting local plugin DLLs into out-dir")
    parser.add_argument(
        "--allow-missing-plugins",
        action="store_true",
        help="Continue if gguf-runtime, lang-cpp, or Vulkan build fails instead of failing closed",
    )
    parser.add_argument(
        "--smoke-test",
        action="store_true",
        help="Run installer/smoke-test.ps1 -KeepInstalled after building the Windows installer",
    )
    parser.add_argument(
        "--install-local",
        action="store_true",
        help="Rotate and install the just-built binaries locally without recompiling",
    )
    parser.add_argument(
        "--build-linux-plugins",
        action="store_true",
        help="Kept for compatibility: Linux artifacts are built by default (see --no-linux)",
    )
    parser.add_argument("--skip-publish", action="store_true", help="Skip wiki, GitLab, and GitHub publishing")
    parser.add_argument(
        "--post-release-hook",
        type=Path,
        help="Optional local script to run after publishing (receives FOOTNOTE_RELEASE_VERSION, FOOTNOTE_RELEASE_TAG, FOOTNOTE_RELEASE_OUT_DIR)",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=DEFAULT_OUT_DIR,
        help=f"Output directory for packaged artifacts (default: {DEFAULT_OUT_DIR})",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        if args.check_tools:
            check_release_tools(
                no_installer=args.no_installer,
                no_linux=args.no_linux,
                no_plugins=args.no_plugins,
                allow_missing_plugins=args.allow_missing_plugins,
                skip_build=args.skip_build,
                skip_publish=args.skip_publish,
            )
            return 0
        ws_version = workspace_version(ROOT)
        version = normalize_version(args.version) if args.version else ws_version
        if version != ws_version:
            raise ReleaseError(
                f"--version {version} does not match Cargo.toml workspace version {ws_version}"
            )
        out_dir = args.out_dir if args.out_dir.is_absolute() else (ROOT / args.out_dir)
        notes = extract_changelog_notes(ROOT / "CHANGELOG.md", version)
        validate_preconditions(ROOT, args.key_file, dry_run=args.dry_run)
        if not args.dry_run:
            if not args.skip_publish:
                verify_release_tag(ROOT, version)
            check_release_tools(
                no_installer=args.no_installer,
                no_linux=args.no_linux,
                no_plugins=args.no_plugins,
                allow_missing_plugins=args.allow_missing_plugins,
                skip_build=args.skip_build,
                skip_publish=args.skip_publish,
            )

        reuse = args.skip_build
        if not args.dry_run and (args.skip_build or args.resume):
            try:
                verify_build_manifest(out_dir, version, head_commit(ROOT))
                reuse = True
            except ReleaseError as err:
                if args.skip_build:
                    raise
                print(f"rebuilding: {err}")
        if reuse:
            print(f"skipping build (reusing the artifacts in {out_dir})")
        else:
            build_artifacts(
                ROOT,
                version,
                out_dir,
                dry_run=args.dry_run,
                allow_missing_plugins=args.allow_missing_plugins,
                smoke_test=args.smoke_test,
                install_local_after=args.install_local,
                linux_release=not args.no_linux,
                allow_no_installer=args.no_installer,
            )
            if not args.no_plugins:
                collect_local_plugin_dlls(out_dir, dry_run=args.dry_run, prebuilt_only=True)

        if not args.dry_run:
            if not args.no_plugins:
                require_prebuilt_plugins(out_dir, allow_missing=args.allow_missing_plugins)
            if not reuse:
                write_build_manifest(out_dir, version, head_commit(ROOT))

        assets = package_and_sign(ROOT, version, out_dir, args.key_file, dry_run=args.dry_run, resume=args.resume)

        if args.install_local and not args.dry_run:
            installed_engine = install_local.default_install_dir() / install_local.exe_name_for_platform()
            if installed_engine.is_file():
                refreshed = refresh_local_installed_plugins(installed_engine, out_dir)
                if refreshed:
                    print(f"refreshed installed local plugin(s) offline: {', '.join(refreshed)}")

        if args.post_release_hook is not None and not args.post_release_hook.expanduser().is_file():
            raise ReleaseError(f"--post-release-hook file not found: {args.post_release_hook}")

        if args.skip_publish:
            print("skipping publish (--skip-publish)")
        else:
            publish_release(ROOT, version, assets, notes, dry_run=args.dry_run)
            if args.post_release_hook is not None:
                run_post_release_hook(args.post_release_hook, version, out_dir, dry_run=args.dry_run)

        print(f"release_local: v{version} {'dry-run ' if args.dry_run else ''}complete")
        return 0
    except ReleaseError as err:
        print(f"release_local: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
