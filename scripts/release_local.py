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
import threading
import time
import zipfile
from pathlib import Path
from typing import Callable, Mapping, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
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


def find_git_bash(which_fn: Callable[[str], str | None] = shutil.which) -> str:
    """Prefer Git Bash over WSL bash.exe on Windows so env vars like WIKI_REMOTE propagate."""
    if os.name == "nt":
        for candidate in (
            Path(r"C:\Program Files\Git\bin\bash.exe"),
            Path(r"C:\Program Files\Git\usr\bin\bash.exe"),
        ):
            if candidate.is_file():
                return str(candidate)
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
    for pattern in ("Footnote-Setup-*.exe*", "footnote-x86_64-*.zip*", "*.dll*", "*.so*", "sha256.sum", "plugins-manifest.json*"):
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
    if os.name == "nt" and len(str(default_target)) > 24 and root.anchor:
        return Path(root.anchor) / ".fn-gguf"
    return default_target


def collect_local_plugin_dlls(
    out_dir: Path,
    *,
    local_app_data: Path | None = None,
    target_dir: Path | None = None,
    dry_run: bool = False,
    prebuilt_only: bool = False,
) -> list[Path]:
    """Copy available local Windows plugin DLLs into `out_dir` for signing and upload.

    When `prebuilt_only=True`, only externally-supplied prebuilt DLLs
    (`pdfium.dll`, `onnxruntime.dll`) are copied so a fresh `build_artifacts()`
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
        if default_target:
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


def verify_built_engine(
    engine_exe: Path,
    *,
    vulkan_enabled: bool,
    which_fn: Callable[[str], str | None] = shutil.which,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> None:
    """Check built footnote.exe does not statically import llama/ggml and carries the Vulkan pin when built."""
    objdump = which_fn("llvm-objdump") or which_fn("llvm-objdump.exe")
    if objdump is None and os.name == "nt":
        default_objdump = Path(r"C:\Program Files\LLVM\bin\llvm-objdump.exe")
        if default_objdump.is_file():
            objdump = str(default_objdump)
    if objdump is not None:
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
    scripts_dir = str(root / "scripts")
    if scripts_dir not in sys.path:
        sys.path.insert(0, scripts_dir)
    import install_local  # noqa: E402

    dest_dir = install_dir if install_dir is not None else install_local.default_install_dir()
    installed: list[Path] = []
    installed_engine = install_local.install_binary(engine_exe, dest_dir)
    install_local.verify_installed(installed_engine, expect_gpu_module=expect_gpu_module)
    installed.append(installed_engine)
    if launcher_exe is not None and launcher_exe.is_file():
        installed.append(install_local.install_binary(launcher_exe, dest_dir))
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


def _win_to_wsl_path(path: Path) -> str:
    """Convert an absolute Windows drive path (`D:\\foo\\bar`) to its WSL mount path (`/mnt/d/foo/bar`)."""
    raw = str(path.resolve())
    if len(raw) >= 2 and raw[1] == ":" and raw[0].isalpha():
        drive = raw[0].lower()
        rest = raw[2:].replace("\\", "/").lstrip("/")
        return f"/mnt/{drive}/{rest}" if rest else f"/mnt/{drive}"
    return raw.replace("\\", "/")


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
        "set -euo pipefail; "
        'export PATH="$HOME/.cargo/bin:$PATH"; '
        "tmp=/tmp/footnote-release-linux; "
        'trap "rm -rf $tmp" EXIT; '
        'rm -rf "$tmp" && mkdir -p "$tmp/release/build/deps"; '
        f"cd {shlex.quote(wsl_root)}; "
        f"out_dir={shlex.quote(wsl_out)}; "
        'CARGO_TARGET_DIR="$tmp" cargo build --release --locked --manifest-path crates/gguf-runtime/Cargo.toml; '
        'out="$(find "$tmp/release/build" -maxdepth 4 -type d -path "*/out" -exec test -d {}/backends \\; -print | head -n 1)"; '
        'test -n "$out" || { echo "missing gguf-runtime out/backends" >&2; exit 1; }; '
        'cp -L "$tmp/release/libfootnote_gguf.so" "$out/lib/libggml-base.so" "$out/lib/libggml.so" "$out/lib/libllama.so" "$out_dir/"; '
        'cp -L "$out"/backends/libggml-cpu-*.so "$out_dir/"; '
        'if readelf -d "$out_dir/libfootnote_gguf.so" | grep -q "libllama-common"; then '
        'echo "unexpected libllama-common NEEDED in libfootnote_gguf.so" >&2; exit 1; fi; '
        'strip --strip-unneeded "$out_dir"/libfootnote_gguf.so "$out_dir"/libggml*.so "$out_dir"/libllama.so; '
        'CARGO_TARGET_DIR="$tmp" cargo build --release --locked --manifest-path crates/lang-cpp/Cargo.toml; '
        'cp -L "$tmp/release/libfootnote_lang_cpp.so" "$out_dir/footnote-lang-cpp-x86_64-unknown-linux-gnu.so"; '
        'strip --strip-unneeded "$out_dir/footnote-lang-cpp-x86_64-unknown-linux-gnu.so"'
    )
    try:
        _run(["wsl", "-e", "bash", "-lc", script], cwd=root, runner=runner)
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
    build_linux_plugins_after: bool = False,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    which_fn: Callable[[str], str | None] = shutil.which,
) -> list[Path]:
    """Build Windows release engine, optional gguf-runtime, and launcher/installer."""
    iscc = find_inno_setup(which_fn=which_fn)
    if iscc is None:
        print(
            "Inno Setup (ISCC.exe) not found on PATH or at "
            r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe."
        )
        print(f"Pinned download URL: {INNO_URL}")
        print(f"Pinned SHA-256:      {INNO_SHA256}")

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
        if build_linux_plugins_after:
            print(f"[dry-run] build Linux plugins (gguf-runtime, lang-cpp) via WSL into {out_dir}")
        if install_local_after:
            print("[dry-run] install built binaries locally without rebuilding")
        return [out_dir / zip_name] + ([out_dir / setup_name] if iscc is not None else [])

    clean_stale_artifacts(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR") or (root / "target"))
    release_dir = target_dir / "release"

    built: list[Path] = []
    vulkan_dll: Path | None = None
    gguf_built = False
    gguf_manifest = root / "crates" / "gguf-runtime" / "Cargo.toml"
    if gguf_manifest.is_file():
        has_vulkan = bool(os.environ.get("VULKAN_SDK") or which_fn("glslc"))
        has_ninja = os.name == "nt" and has_vulkan and bool(which_fn("ninja") or which_fn("ninja.exe"))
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
            elif os.name == "nt":
                gguf_cmd.extend(["-j", "1"])
                gguf_env["CMAKE_BUILD_PARALLEL_LEVEL"] = "1"
        try:
            attempts = GGUF_BUILD_ATTEMPTS if has_ninja else 1
            last_err: ReleaseError | None = None
            for attempt in range(1, attempts + 1):
                try:
                    _run(gguf_cmd, cwd=root, env=gguf_env, runner=runner)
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
                _run(gguf_base_cmd, cwd=root, env=gguf_env, runner=runner)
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
            _run(lang_cpp_cmd, cwd=root, runner=runner)
            lang_cpp_src = root / "crates" / "lang-cpp" / "target" / "release" / "footnote_lang_cpp.dll"
            if not lang_cpp_src.is_file():
                lang_cpp_src = release_dir / "footnote_lang_cpp.dll"
            if lang_cpp_src.is_file():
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
    elif gguf_built:
        engine_cmd.extend(["--features", "llama"])
    _run(engine_cmd, cwd=root, env=engine_env, runner=runner)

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

    if build_linux_plugins_after:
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
        and p.name not in ("sha256.sum", "plugins-manifest.json")
    ]
    if not files:
        raise ReleaseError(f"no release artifacts found in {out_dir}")
    return files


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


def package_and_sign(
    root: Path,
    version: str,
    out_dir: Path,
    key_file: Path,
    *,
    dry_run: bool,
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

    file_args: list[str] = []
    for artifact in to_sign:
        file_args.extend(["--file", str(artifact)])

    _run(
        [sys.executable, str(sign_script), "--key-file", str(resolved_key), "--version", version, *file_args],
        cwd=root,
        runner=runner,
    )
    _run(
        [sys.executable, str(sign_script), "--verify", "--pubkey", RELEASE_PUBLIC_KEY, "--version", version, *file_args],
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
    view = _run(["glab", "release", "view", tag], cwd=root, capture=True, check=False, runner=runner)
    if view.returncode != 0:
        _run(
            ["glab", "release", "create", tag, "--name", tag, "--notes-file", str(notes_file)],
            cwd=root,
            runner=runner,
        )

    attached_lock = threading.Lock()
    attached = {
        link["name"]
        for link in _gitlab_release_links(root, tag, runner=runner)
        if isinstance(link, dict) and isinstance(link.get("name"), str)
    }
    missing = [asset for asset in assets if asset.name not in attached]

    def upload_one(asset: Path) -> None:
        with attached_lock:
            if asset.name in attached:
                return
        for attempt in range(1, max_attempts + 1):
            proc = _run(
                ["glab", "release", "upload", tag, str(asset)],
                cwd=root,
                capture=True,
                check=False,
                runner=runner,
            )
            if proc.returncode == 0:
                with attached_lock:
                    attached.add(asset.name)
                return
            try:
                refreshed = {
                    link["name"]
                    for link in _gitlab_release_links(root, tag, runner=runner)
                    if isinstance(link, dict) and isinstance(link.get("name"), str)
                }
                with attached_lock:
                    attached.update(refreshed)
                    if asset.name in attached:
                        return
            except ReleaseError:
                pass
            if attempt == max_attempts:
                detail = (proc.stderr or proc.stdout or "").strip()
                suffix = f": {detail}" if detail else ""
                raise ReleaseError(
                    f"failed uploading {asset.name} to GitLab release {tag} after {max_attempts} attempts "
                    f"(exit {proc.returncode}){suffix}"
                )
            sleep_fn(2 * attempt)

    if max_workers > 1 and len(missing) > 1:
        with concurrent.futures.ThreadPoolExecutor(max_workers=min(max_workers, len(missing))) as pool:
            futures = [pool.submit(upload_one, asset) for asset in missing]
            for fut in concurrent.futures.as_completed(futures):
                fut.result()
    else:
        for asset in missing:
            upload_one(asset)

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
        expected_url = f"{prefix}{name}"
        direct_url = link.get("direct_asset_url", "")
        if direct_url != expected_url:
            raise ReleaseError(
                f"GitLab release {tag} direct_asset_url mismatch for {name}: {direct_url!r} != {expected_url!r}"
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


def _parse_github_assets(stdout: str, tag: str) -> set[str]:
    names, _ = _parse_github_release(stdout, tag)
    return set(names)


def _github_release_assets(
    root: Path,
    tag: str,
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> set[str]:
    proc = _run(
        ["gh", "release", "view", tag, "--repo", GITHUB_REPO, "--json", "assets"],
        cwd=root,
        capture=True,
        runner=runner,
    )
    return _parse_github_assets(proc.stdout, tag)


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
            missing.append(asset)
    for start in range(0, len(missing), batch_size):
        batch = missing[start : start + batch_size]
        batch_names = [asset.name for asset in batch]
        for attempt in range(1, max_attempts + 1):
            proc = _run(
                [
                    "gh",
                    "release",
                    "upload",
                    tag,
                    "--repo",
                    GITHUB_REPO,
                    "--clobber",
                    *[str(asset) for asset in batch],
                ],
                cwd=root,
                capture=True,
                check=False,
                runner=runner,
            )
            if proc.returncode == 0:
                break
            if attempt == max_attempts:
                detail = (proc.stderr or proc.stdout or "").strip()
                suffix = f": {detail}" if detail else ""
                raise ReleaseError(
                    f"failed uploading GitHub batch {batch_names} to {GITHUB_REPO} {tag} after {max_attempts} attempts "
                    f"(exit {proc.returncode}){suffix}"
                )
            sleep_fn(2 * attempt)

    if assets:
        final_assets = _github_release_assets(root, tag, runner=runner)
        expected = {asset.name for asset in assets}
        if not expected.issubset(final_assets) or final_assets != expected:
            raise ReleaseError(
                f"GitHub release {tag} on {GITHUB_REPO} asset mismatch: count={len(final_assets)}, "
                f"missing={sorted(expected - final_assets)}, extra={sorted(final_assets - expected)}"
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
    parser.add_argument("--skip-build", action="store_true", help="Skip cargo/launcher builds and package existing artifacts")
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
        help="Also build Linux x86_64 gguf-runtime and lang-cpp .so plugins via WSL",
    )
    parser.add_argument("--skip-publish", action="store_true", help="Skip wiki, GitLab, and GitHub publishing")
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
        version = normalize_version(args.version) if args.version else workspace_version(ROOT)
        out_dir = args.out_dir if args.out_dir.is_absolute() else (ROOT / args.out_dir)
        notes = extract_changelog_notes(ROOT / "CHANGELOG.md", version)
        validate_preconditions(ROOT, args.key_file, dry_run=args.dry_run)

        if args.skip_build:
            print("skipping build (--skip-build)")
        else:
            build_artifacts(
                ROOT,
                version,
                out_dir,
                dry_run=args.dry_run,
                allow_missing_plugins=args.allow_missing_plugins,
                smoke_test=args.smoke_test,
                install_local_after=args.install_local,
                build_linux_plugins_after=args.build_linux_plugins,
            )

        if not args.no_plugins:
            collect_local_plugin_dlls(
                out_dir,
                dry_run=args.dry_run,
                prebuilt_only=not args.skip_build,
            )

        assets = package_and_sign(ROOT, version, out_dir, args.key_file, dry_run=args.dry_run)

        if args.install_local and not args.dry_run:
            scripts_dir = str(ROOT / "scripts")
            if scripts_dir not in sys.path:
                sys.path.insert(0, scripts_dir)
            import install_local  # noqa: E402

            installed_engine = install_local.default_install_dir() / install_local.exe_name_for_platform()
            if installed_engine.is_file():
                refreshed = refresh_local_installed_plugins(installed_engine, out_dir)
                if refreshed:
                    print(f"refreshed installed local plugin(s) offline: {', '.join(refreshed)}")

        if args.skip_publish:
            print("skipping publish (--skip-publish)")
        else:
            publish_release(ROOT, version, assets, notes, dry_run=args.dry_run)

        print(f"release_local: v{version} {'dry-run ' if args.dry_run else ''}complete")
        return 0
    except ReleaseError as err:
        print(f"release_local: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
