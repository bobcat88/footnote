#!/usr/bin/env python3
"""Rebuild and install the local Footnote binary, preserving gpu-module on Windows."""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence


BINARY_MARKERS = (b"llama.dll", b"ggml-vulkan.dll")


def default_install_dir(
    platform: str = sys.platform,
    env: Mapping[str, str] | None = None,
) -> Path:
    """Return the default install directory for the current platform."""
    env_map = os.environ if env is None else env
    if platform == "win32":
        local_app_data = env_map.get("LOCALAPPDATA")
        base = Path(local_app_data) if local_app_data else Path.home() / "AppData" / "Local"
        return base / "Programs" / "footnote"
    return Path.home() / ".local" / "bin"


def exe_name_for_platform(platform: str = sys.platform) -> str:
    """Return the Footnote binary filename for the given platform."""
    return "footnote.exe" if platform == "win32" else "footnote"


def _has_gpu_dlls(install_dir: Path) -> bool:
    if not install_dir.is_dir():
        return False
    if (install_dir / "llama.dll").is_file():
        return True
    return any(p.is_file() for p in install_dir.glob("ggml*.dll"))


def _has_binary_markers(exe_path: Path) -> bool:
    if not exe_path.is_file():
        return False
    try:
        data = exe_path.read_bytes()
    except OSError:
        return False
    return any(marker in data for marker in BINARY_MARKERS)


def _status_indicates_gpu_module(
    exe_path: Path,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> bool:
    if not exe_path.is_file():
        return False
    try:
        res = runner(
            [str(exe_path), "status"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
    except OSError:
        return False
    if res.returncode != 0:
        return False
    try:
        payload = json.loads(res.stdout)
    except (ValueError, TypeError):
        return False
    if not isinstance(payload, dict):
        return False
    embedding_device = payload.get("embedding_device") or {}
    models = payload.get("models") or {}
    return bool(
        embedding_device.get("gpu_module_built") is True
        or models.get("llama") is True
    )


def detect_required_features(
    install_dir: Path,
    explicit_features: str | None = None,
    no_gpu_module: bool = False,
    platform: str = sys.platform,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> str:
    """Determine Cargo --features string to preserve gpu-module when needed."""
    if no_gpu_module:
        return ""
    if explicit_features is not None:
        return explicit_features.strip()
    if platform != "win32":
        return ""

    exe_path = install_dir / exe_name_for_platform(platform)
    if (
        _has_gpu_dlls(install_dir)
        or _has_binary_markers(exe_path)
        or _status_indicates_gpu_module(exe_path, runner=runner)
    ):
        return "gpu-module"
    return ""


def features_include_gpu_module(features: str) -> bool:
    """Return True if the comma/space-separated feature list includes gpu-module."""
    tokens = [tok.strip() for tok in features.replace(",", " ").split() if tok.strip()]
    return "gpu-module" in tokens


def build_env(
    base_env: Mapping[str, str],
    use_gpu_module: bool,
    platform: str = sys.platform,
    llvm_bin: Path = Path(r"C:\Program Files\LLVM\bin"),
) -> dict[str, str]:
    """Prepare environment variables for cargo build."""
    env = dict(base_env)
    if platform == "win32" and use_gpu_module:
        env["RUSTC_WRAPPER"] = ""
        env["CMAKE_BUILD_PARALLEL_LEVEL"] = "1"
        env["MSBUILDDISABLENODEREUSE"] = "1"
        if not env.get("LIBCLANG_PATH") and llvm_bin.exists():
            env["LIBCLANG_PATH"] = str(llvm_bin)
    return env


def build_cargo_cmd(features: str) -> list[str]:
    """Build the cargo build command list."""
    cmd = ["cargo", "build", "--locked", "--release"]
    if features:
        cmd.extend(["--features", features])
    return cmd


def install_binary(
    built_exe: Path,
    install_dir: Path,
    now: dt.datetime | None = None,
) -> Path:
    """Rotate any existing binary to .replaced-<timestamp> and copy the new one."""
    install_dir.mkdir(parents=True, exist_ok=True)
    dest = install_dir / built_exe.name
    if dest.exists():
        stamp = (now or dt.datetime.now()).strftime("%Y%m%d-%H%M%S")
        backup = install_dir / f"{built_exe.name}.replaced-{stamp}"
        counter = 1
        while backup.exists():
            backup = install_dir / f"{built_exe.name}.replaced-{stamp}-{counter}"
            counter += 1
        dest.rename(backup)
    shutil.copy2(built_exe, dest)
    return dest


def verify_installed(
    exe_path: Path,
    expect_gpu_module: bool,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> dict[str, Any]:
    """Run `<exe> status` and verify gpu-module is active when expected."""
    res = runner(
        [str(exe_path), "status"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(
            f"{exe_path} status exited with {res.returncode}: {res.stderr.strip()}"
        )
    try:
        payload = json.loads(res.stdout)
    except (ValueError, TypeError) as exc:
        raise RuntimeError(f"{exe_path} status returned invalid JSON: {exc}") from exc

    if expect_gpu_module:
        llama_ok = (payload.get("models") or {}).get("llama") is True
        gpu_ok = (payload.get("embedding_device") or {}).get("gpu_module_built") is True
        if not (llama_ok and gpu_ok):
            raise RuntimeError(
                "Installed binary is missing gpu-module support "
                f"(models.llama={llama_ok}, embedding_device.gpu_module_built={gpu_ok})"
            )
    return payload


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Rebuild and install the local Footnote binary."
    )
    parser.add_argument(
        "--install-dir",
        type=Path,
        default=None,
        help="Target install directory (defaults to %%LOCALAPPDATA%%\\Programs\\footnote on Windows).",
    )
    parser.add_argument(
        "--features",
        default=None,
        help="Explicit Cargo --features value (overrides auto-detection).",
    )
    parser.add_argument(
        "--no-gpu-module",
        action="store_true",
        help="Disable gpu-module auto-detection and build without extra features.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print planned build/install JSON without building or copying.",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    install_dir = args.install_dir if args.install_dir is not None else default_install_dir()
    features = detect_required_features(
        install_dir=install_dir,
        explicit_features=args.features,
        no_gpu_module=args.no_gpu_module,
    )
    use_gpu_module = features_include_gpu_module(features)
    env = build_env(os.environ, use_gpu_module=use_gpu_module)
    cargo_cmd = build_cargo_cmd(features)
    exe_name = exe_name_for_platform()
    target_dir = Path(env.get("CARGO_TARGET_DIR") or "target")
    built_exe = target_dir / "release" / exe_name
    target_exe = install_dir / exe_name

    if args.dry_run:
        plan = {
            "env": {
                k: env[k]
                for k in (
                    "RUSTC_WRAPPER",
                    "CMAKE_BUILD_PARALLEL_LEVEL",
                    "MSBUILDDISABLENODEREUSE",
                    "LIBCLANG_PATH",
                )
                if k in env
            },
            "features": features,
            "cargo_cmd": cargo_cmd,
            "install_dir": str(install_dir),
            "target_exe": str(target_exe),
            "expect_gpu_module": use_gpu_module,
        }
        print(json.dumps(plan, indent=2))
        return 0

    build_res = subprocess.run(cargo_cmd, env=env, check=False)
    if build_res.returncode != 0:
        return build_res.returncode

    installed_exe = install_binary(built_exe, install_dir)
    verify_installed(installed_exe, expect_gpu_module=use_gpu_module)
    print(f"Installed {installed_exe} (gpu_module={use_gpu_module})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
