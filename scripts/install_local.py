#!/usr/bin/env python3
"""Rebuild and install the local Footnote binary, preserving gpu-module on Windows.

Since #458 the engine links no llama.cpp: GGUF models run on the optional GGUF runtime, a signed plugin in the state folder.
Libraries that older installers put beside the engine (llama.dll, ggml*.dll, ggml-cpu-*.dll) are set aside. A local build has
no published runtime of its version, so `--gguf-runtime` builds crates/gguf-runtime and places it with an install receipt, as
`footnote plugins install gguf-runtime` would, for this machine only (no release signature: source "local-build")."""

from __future__ import annotations

import argparse
import datetime as dt
import glob
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import file_sha256  # noqa: E402

BINARY_MARKERS = (b"llama.dll", b"ggml-vulkan.dll", b"footnote_gguf")
# What installers and local builds before #458 put beside the engine; the engine no longer loads them from there.
LLAMA_DLLS = ("llama.dll", "ggml.dll", "ggml-base.dll", "llama-common.dll")
RUNTIME_MANIFEST = Path("crates") / "gguf-runtime" / "Cargo.toml"
LAUNCHER_DIR = Path("apps") / "launcher"
# Same pattern as cargo_retry in scripts/check.sh: the failures that are sccache's, not the code's.
SCCACHE_FAILURE = re.compile(r"os error 206|sccache: error:")
# Read at build time by src/plugins/spec.rs: the engine then accepts only a GPU module with this SHA-256.
GPU_PIN_ENV = "FOOTNOTE_PLUGIN_PINNED_SHA256_GPU_VULKAN"


def launcher_exe_name(platform: str = sys.platform) -> str:
    """Return the launcher binary filename for the given platform."""
    return "footnote-launcher.exe" if platform == "win32" else "footnote-launcher"


LAUNCHER_EXE = launcher_exe_name()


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
    overlap = max((len(m) for m in BINARY_MARKERS), default=1) - 1
    tail = b""
    try:
        with exe_path.open("rb") as f:
            while True:
                chunk = f.read(1 << 20)
                if not chunk:
                    return False
                window = tail + chunk
                if any(marker in window for marker in BINARY_MARKERS):
                    return True
                tail = window[-overlap:] if overlap > 0 else b""
    except OSError:
        return False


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
    builds_llama: bool,
    platform: str = sys.platform,
    llvm_bin: Path = Path(r"C:\Program Files\LLVM\bin"),
) -> dict[str, str]:
    """Prepare environment variables for cargo build; building llama.cpp (the GGUF runtime) needs a steadier CMake."""
    env = dict(base_env)
    if platform == "win32" and builds_llama:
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


def build_launcher_cmd() -> list[str]:
    """Build the Tauri CLI command list for the launcher release binary."""
    return ["npx", "tauri", "build", "--no-bundle"]


def run_teed(
    cmd: Sequence[str],
    env: Mapping[str, str],
    cwd: Path | None = None,
    check: bool = False,
) -> subprocess.CompletedProcess[str]:
    """Run a build, echoing its output as it arrives and also returning it (stderr merged into stdout)."""
    sys.stdout.flush()
    echo = getattr(sys.stdout, "buffer", None)
    lines: list[str] = []
    with subprocess.Popen(cmd, env=dict(env), cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as proc:
        assert proc.stdout is not None
        for raw in proc.stdout:
            lines.append(raw.decode("utf-8", errors="replace"))
            if echo is None:
                sys.stdout.write(lines[-1])
            else:
                echo.write(raw)
                echo.flush()
    res = subprocess.CompletedProcess(list(cmd), proc.returncode, "".join(lines), "")
    if check:
        res.check_returncode()
    return res


def cargo_retry(
    cmd: Sequence[str],
    env: Mapping[str, str],
    cwd: Path | None = None,
    runner: Callable[..., subprocess.CompletedProcess[str]] = run_teed,
) -> int:
    """Run a cargo-backed build with the caller's RUSTC_WRAPPER; retry once without it on an sccache failure."""
    res = runner(cmd, env=dict(env), cwd=cwd, check=False)
    if res.returncode == 0 or not SCCACHE_FAILURE.search(f"{res.stdout or ''}{res.stderr or ''}"):
        return res.returncode
    print("sccache failed; retrying once with RUSTC_WRAPPER empty", flush=True)
    return runner(cmd, env={**env, "RUSTC_WRAPPER": ""}, cwd=cwd, check=False).returncode


def launcher_target_dir(
    env: Mapping[str, str],
    launcher_dir: Path = LAUNCHER_DIR,
) -> Path:
    """Cargo target directory for apps/launcher: CARGO_TARGET_DIR when set, else src-tauri/target."""
    if env.get("CARGO_TARGET_DIR"):
        return Path(env["CARGO_TARGET_DIR"]).resolve()
    return launcher_dir / "src-tauri" / "target"


def launcher_built_exe(
    env: Mapping[str, str],
    launcher_dir: Path = LAUNCHER_DIR,
    platform: str = sys.platform,
) -> Path:
    """Resolve the built launcher binary path."""
    return launcher_target_dir(env, launcher_dir=launcher_dir) / "release" / launcher_exe_name(platform)


def stale_llama_dlls(install_dir: Path) -> list[Path]:
    """llama.cpp libraries beside the engine that an install before #458 left there."""
    if not install_dir.is_dir():
        return []
    found = [install_dir / n for n in LLAMA_DLLS if (install_dir / n).is_file()]
    found += sorted(p for p in install_dir.glob("ggml-cpu-*.dll") if p.is_file())
    return found


def backup_stamp(now: dt.datetime | None = None) -> str:
    """UTC YYYYMMDDHHMMSS, as src/update.rs names replaced binaries, so both sort together. A naive `now` is already UTC."""
    moment = now or dt.datetime.now(dt.timezone.utc)
    if moment.tzinfo is not None:
        moment = moment.astimezone(dt.timezone.utc)
    return moment.strftime("%Y%m%d%H%M%S")


def next_replaced_path(path: Path, stamp: str) -> Path:
    """A free `<name>.replaced-<stamp>` beside `path`; the `-001` suffix sorts after the bare name, as in src/update.rs."""
    dest = path.with_name(f"{path.name}.replaced-{stamp}")
    counter = 1
    while dest.exists() or dest.is_symlink():
        dest = path.with_name(f"{path.name}.replaced-{stamp}-{counter:03}")
        counter += 1
    return dest


def prune_replaced(exe: Path) -> None:
    """Keep the newest `<exe>.replaced-*` copy (the one `footnote rollback` uses); one still in use stays for later."""
    copies = sorted(exe.parent.glob(f"{glob.escape(exe.name)}.replaced-*"), key=lambda p: p.name, reverse=True)
    for old in copies[1:]:
        try:
            old.unlink()
        except OSError:
            pass


def set_aside(paths: Sequence[Path], now: dt.datetime | None = None) -> list[Path]:
    """Rename each file to <name>.replaced-<timestamp> (a running engine may still hold it); return the new paths."""
    stamp = backup_stamp(now)
    moved = []
    for p in paths:
        dest = next_replaced_path(p, stamp)
        p.rename(dest)
        moved.append(dest)
    return moved


def default_state_dir(platform: str = sys.platform, env: Mapping[str, str] | None = None) -> Path:
    """The engine's state folder (crates/core/src/state.rs): FOOTNOTE_STATE_DIR, else the per-user default."""
    env_map = os.environ if env is None else env
    if env_map.get("FOOTNOTE_STATE_DIR"):
        return Path(env_map["FOOTNOTE_STATE_DIR"])
    if platform == "win32":
        base = Path(env_map["LOCALAPPDATA"]) if env_map.get("LOCALAPPDATA") else Path.home() / "AppData" / "Local"
    else:
        base = Path(env_map["XDG_STATE_HOME"]) if env_map.get("XDG_STATE_HOME") else Path.home() / ".local" / "state"
    return base / "footnote"


def runtime_target_dir(env: Mapping[str, str], manifest: Path = RUNTIME_MANIFEST) -> Path:
    """Cargo target directory for crates/gguf-runtime: CARGO_TARGET_DIR when set, else beside its own Cargo.toml."""
    if env.get("CARGO_TARGET_DIR"):
        return Path(env["CARGO_TARGET_DIR"]).resolve()
    return manifest.parent / "target"


def runtime_build_files(target_dir: Path, platform: str = sys.platform) -> dict[str, Path]:
    """The files of a crates/gguf-runtime release build: its library, llama.cpp's libraries and every CPU module."""
    prefix, suffix = ("", ".dll") if platform == "win32" else ("lib", ".so")
    release = target_dir / "release"
    outs = sorted(
        (p.parent for p in (release / "build").glob("**/out/backends") if p.is_dir()),
        key=lambda p: p.stat().st_mtime,
    )
    if not outs:
        raise RuntimeError(f"no llama.cpp build under {release / 'build'}; build crates/gguf-runtime first")
    out = outs[-1]
    libs = out / ("bin" if platform == "win32" else "lib")
    files = {f"{prefix}footnote_gguf{suffix}": release / f"{prefix}footnote_gguf{suffix}"}
    for stem in ("ggml-base", "ggml", "llama"):
        name = f"{prefix}{stem}{suffix}"
        lib = libs / name
        if platform != "win32":
            # CMake leaves lib<stem>.so as a symlink to a versioned file; place_gguf_runtime refuses symlinks.
            try:
                real = lib.resolve(strict=True)
            except FileNotFoundError:
                pass  # reported with the other missing files below
            else:
                if not real.is_relative_to(out.resolve()):
                    raise RuntimeError(f"refusing {lib}: it resolves outside the build folder, to {real}")
                lib = real
        files[name] = lib
    for p in sorted((out / "backends").glob(f"{prefix}ggml-cpu-*{suffix}")):
        files[p.name] = p
    missing = [str(p) for p in files.values() if not p.is_file()]
    if missing:
        raise RuntimeError(f"missing runtime build files: {', '.join(missing)}")
    return files


def _reject_symlink(path: Path) -> None:
    if path.is_symlink():
        raise RuntimeError(f"refusing symlinked path: {path}")


def _atomic_write_text(path: Path, text: str) -> None:
    import tempfile

    _reject_symlink(path)
    fd, tmp_name = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(text)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def _next_replaced_backup(dest: Path, stem: str, now: int) -> Path:
    """Return a hidden non-library backup path safe against stray-DLL checks."""
    candidate = dest / f".{stem}.replaced-{now}"
    counter = 1
    while candidate.exists():
        candidate = dest / f".{stem}.replaced-{now}-{counter}"
        counter += 1
    _reject_symlink(candidate)
    return candidate


def _replace_file_resilient(
    tmp: Path,
    target: Path,
    *,
    now: int,
    sleep_fn: Callable[[float], None] = time.sleep,
    max_attempts: int = 4,
) -> Path | None:
    """Replace `target` with `tmp`, retrying transient PermissionErrors and rotating locked files aside."""
    last_err: PermissionError | None = None
    for attempt in range(1, max_attempts + 1):
        try:
            os.replace(tmp, target)
            return None
        except PermissionError as err:
            last_err = err
            if attempt < max_attempts:
                sleep_fn(0.2 * (2 ** (attempt - 1)))

    if not target.exists():
        raise RuntimeError(
            f"could not place {target} ({last_err}); stop any running Footnote process and try again"
        ) from last_err

    backup = _next_replaced_backup(target.parent, target.stem, now)
    try:
        target.rename(backup)
    except PermissionError as err:
        raise RuntimeError(
            f"could not replace {target} ({err}); stop any running Footnote daemon or tray process and try again"
        ) from err

    try:
        os.replace(tmp, target)
    except OSError as err:
        try:
            backup.rename(target)
        except OSError:
            pass
        raise RuntimeError(
            f"could not place {target} ({err}); stop any running Footnote daemon or tray process and try again"
        ) from err

    try:
        backup.unlink(missing_ok=True)
        return None
    except PermissionError:
        return backup


def place_gguf_runtime(
    offer: Mapping[str, Any],
    built: Mapping[str, Path],
    state_dir: Path,
    now: int,
    *,
    sleep_fn: Callable[[float], None] = time.sleep,
    max_replace_attempts: int = 4,
) -> Path:
    """Place the runtime files the engine's offer names (its CPU module for this processor) and the install receipt, as
    `footnote plugins install gguf-runtime` writes them. Returns the receipt path."""
    import tempfile

    plugin = offer["plugin"]
    names = list(plugin["files"])
    _reject_symlink(state_dir)
    plugins_dir = state_dir / "plugins"
    _reject_symlink(plugins_dir)
    dest = plugins_dir / plugin["id"]
    _reject_symlink(dest)
    dest.mkdir(parents=True, exist_ok=True)
    retained_backups: set[Path] = set()
    for name in names:
        if name not in built:
            raise RuntimeError(f"the runtime build has no {name}")
        src = built[name]
        _reject_symlink(src)
        target = dest / name
        _reject_symlink(target)
        fd, tmp_name = tempfile.mkstemp(dir=dest, prefix=f".{name}.", suffix=".tmp")
        os.close(fd)
        tmp = Path(tmp_name)
        try:
            shutil.copy2(src, tmp)
            retained = _replace_file_resilient(
                tmp, target, now=now, sleep_fn=sleep_fn, max_attempts=max_replace_attempts
            )
            if retained is not None:
                retained_backups.add(retained)
        except BaseException:
            tmp.unlink(missing_ok=True)
            raise
    # A library the receipt does not list would make the engine refuse the folder.
    for stray in dest.iterdir():
        if (stray.suffix.lower() in (".dll", ".so") or ".so." in stray.name.lower()) and stray.name not in names:
            try:
                stray.unlink()
            except PermissionError:
                backup = _next_replaced_backup(dest, stray.stem, now)
                try:
                    stray.rename(backup)
                except PermissionError as err:
                    raise RuntimeError(
                        f"could not remove or rotate stray library {stray} ({err}); stop any running Footnote daemon or tray process and try again"
                    ) from err
                retained_backups.add(backup)
    for old_backup in dest.glob(".*.replaced-*"):
        if old_backup in retained_backups or not old_backup.is_file():
            continue
        try:
            old_backup.unlink()
        except PermissionError:
            pass
    if retained_backups:
        print(
            f"Note: {len(retained_backups)} old GGUF runtime file(s) stayed in use; "
            "restart any running Footnote daemon/tray process to load the updated runtime."
        )
    main_file = dest / names[0]
    receipt = {
        "id": plugin["id"], "name": plugin["name"], "platform": plugin["platform"], "version": plugin["version"],
        "abi_version": plugin["abi_version"], "sha256": file_sha256(main_file), "size_bytes": main_file.stat().st_size,
        "source": "local-build", "path": str(main_file), "installed_at": now, "verified_at": now,
        "signature_key_id": None, "manifest_verified": False, "provider": None,
        "files": [
            {"name": n, "sha256": file_sha256(dest / n), "size_bytes": (dest / n).stat().st_size} for n in names[1:]
        ],
    }
    path = dest / "installed.json"
    _atomic_write_text(path, json.dumps(receipt, indent=2))
    return path


def install_gguf_runtime(
    exe_path: Path,
    target_dir: Path,
    env: Mapping[str, str],
    runner: Callable[..., subprocess.CompletedProcess[str]] | None = None,
) -> Path | None:
    """Build crates/gguf-runtime and place it for the installed engine."""
    build_cmd = ["cargo", "build", "--locked", "--release", "--manifest-path", str(RUNTIME_MANIFEST)]
    returncode = cargo_retry(build_cmd, env, runner=runner or run_teed)
    if returncode != 0:
        raise RuntimeError(f"building the GGUF runtime failed with exit code {returncode}")
    offer_res = (runner or subprocess.run)(
        [str(exe_path), "plugins", "install", "gguf-runtime"], capture_output=True, text=True, encoding="utf-8", check=False
    )
    if offer_res.returncode != 0:
        raise RuntimeError(f"querying gguf-runtime offer failed (exit {offer_res.returncode}): {offer_res.stderr.strip()}")
    offer = json.loads(offer_res.stdout)
    if not offer.get("needs_consent") and offer.get("installed"):
        raise RuntimeError("the engine installed the GGUF runtime itself (company pre-approval); nothing to place")
    if "plugin" not in offer:
        return None
    return place_gguf_runtime(offer, runtime_build_files(target_dir), default_state_dir(), int(dt.datetime.now().timestamp()))


def install_binary(
    built_exe: Path,
    install_dir: Path,
    now: dt.datetime | None = None,
) -> Path:
    """Stage the new binary beside the old one, rotate that to .replaced-<timestamp>, then move the new one in."""
    import tempfile

    install_dir.mkdir(parents=True, exist_ok=True)
    dest = install_dir / built_exe.name
    _reject_symlink(dest)
    moment = now or dt.datetime.now(dt.timezone.utc)
    fd, tmp_name = tempfile.mkstemp(dir=install_dir, prefix=f".{built_exe.name}.", suffix=".tmp")
    os.close(fd)
    tmp = Path(tmp_name)
    backup: Path | None = None
    try:
        shutil.copy2(built_exe, tmp)
        if dest.exists():
            backup = next_replaced_path(dest, backup_stamp(moment))
            dest.rename(backup)
        _replace_file_resilient(tmp, dest, now=int(moment.timestamp()))
    except BaseException:
        tmp.unlink(missing_ok=True)
        if backup is not None and backup.exists() and not dest.exists():
            backup.rename(dest)
        raise
    prune_replaced(dest)
    return dest


# Matches the running tray by its full image path only, so a launcher started from another folder is left alone.
_STOP_LAUNCHER_PS = (
    "$p = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $env:FOOTNOTE_LAUNCHER_PATH }); "
    "if ($p) { $p | Stop-Process -Force; $p | Wait-Process -Timeout 10; 'stopped' }"
)


def install_launcher(
    built_exe: Path,
    install_dir: Path,
    *,
    platform: str = sys.platform,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    spawn: Callable[..., Any] = subprocess.Popen,
) -> Path:
    """Install the Launcher, restarting the tray that runs from exactly that path. It is stopped first: a second instance
    hands over to the running one and exits (tauri-plugin-single-instance), so starting alone would keep the old binary."""
    dest = install_dir / built_exe.name
    stopped = False
    if platform == "win32":
        shell = shutil.which("pwsh") or shutil.which("powershell") or "powershell"
        res = runner(
            [shell, "-NoProfile", "-NonInteractive", "-Command", _STOP_LAUNCHER_PS],
            env={**os.environ, "FOOTNOTE_LAUNCHER_PATH": str(dest.resolve())},
            capture_output=True,
            text=True,
            check=False,
        )
        stopped = "stopped" in (res.stdout or "")
    try:
        return install_binary(built_exe, install_dir)
    finally:
        # Also after a failed install: the old binary is back in place and the tray must not stay closed.
        if stopped and dest.exists():
            flags = getattr(subprocess, "DETACHED_PROCESS", 0) | getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
            spawn([str(dest), "--tray"], creationflags=flags, close_fds=True)
            print(f"Restarted {dest} --tray")


def verified_gpu_pin(state_dir: Path) -> str | None:
    """SHA-256 of the installed Vulkan module, when its receipt records a release signature and the DLL still matches it."""
    receipt = state_dir / "plugins" / "gpu-vulkan" / "installed.json"
    module = state_dir / "gpu" / "ggml-vulkan.dll"
    try:
        data = json.loads(receipt.read_text(encoding="utf-8"))
        if not (data.get("id") == "gpu-vulkan" and data.get("signature_key_id")):
            return None
        digest = file_sha256(module)
    except (OSError, ValueError, AttributeError):
        return None
    return digest if digest == data.get("sha256") else None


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
        "--gguf-runtime",
        action="store_true",
        help="Also build crates/gguf-runtime and place it in the state folder for this machine (local build, unsigned).",
    )
    parser.add_argument(
        "--no-gguf-runtime",
        action="store_true",
        help="Skip auto-rebuilding crates/gguf-runtime even when it is already installed in the state folder.",
    )
    parser.add_argument(
        "--launcher",
        action="store_true",
        help="Also rebuild and rotate footnote-launcher.exe via npx tauri build --no-bundle in apps/launcher.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print planned build/install JSON without building or copying.",
    )
    return parser.parse_args(argv)


def should_install_gguf_runtime(
    explicit: bool,
    disabled: bool,
    state_dir: Path | None = None,
) -> bool:
    """Auto-rebuild the local GGUF runtime when it is already installed, unless opted out."""
    if disabled:
        return False
    if explicit:
        return True
    base = default_state_dir() if state_dir is None else state_dir
    return (base / "plugins" / "gguf-runtime" / "installed.json").is_file()


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    install_dir = args.install_dir if args.install_dir is not None else default_install_dir()
    features = detect_required_features(
        install_dir=install_dir,
        explicit_features=args.features,
        no_gpu_module=args.no_gpu_module,
    )
    use_gpu_module = features_include_gpu_module(features)
    build_gguf = should_install_gguf_runtime(args.gguf_runtime, args.no_gguf_runtime)
    env = build_env(os.environ, builds_llama=build_gguf)
    if use_gpu_module and not env.get(GPU_PIN_ENV):
        pin = verified_gpu_pin(default_state_dir())
        if pin:
            env[GPU_PIN_ENV] = pin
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
                    GPU_PIN_ENV,
                )
                if k in env
            },
            "features": features,
            "cargo_cmd": cargo_cmd,
            "install_dir": str(install_dir),
            "target_exe": str(target_exe),
            "expect_gpu_module": use_gpu_module,
            "gguf_runtime": build_gguf,
            "launcher": args.launcher,
            "stale_llama_dlls": [str(p) for p in stale_llama_dlls(install_dir)],
        }
        if args.launcher:
            plan["launcher_cmd"] = build_launcher_cmd()
            plan["launcher_cwd"] = str(LAUNCHER_DIR)
            plan["launcher_built_exe"] = str(launcher_built_exe(env))
            plan["launcher_target_exe"] = str(install_dir / LAUNCHER_EXE)
        print(json.dumps(plan, indent=2))
        return 0

    build_code = cargo_retry(cargo_cmd, env)
    if build_code != 0:
        return build_code

    installed_exe = install_binary(built_exe, install_dir)
    for moved in set_aside(stale_llama_dlls(install_dir)):
        print(f"Set aside {moved} (llama.cpp is the optional GGUF runtime since #458)")
    verify_installed(installed_exe, expect_gpu_module=use_gpu_module)
    if build_gguf:
        receipt = install_gguf_runtime(installed_exe, runtime_target_dir(env), env)
        if receipt is not None:
            print(f"Placed the GGUF runtime ({receipt})")
        else:
            print("Skipped GGUF runtime placement (engine built without llama)")
    print(f"Installed {installed_exe} (gpu_module={use_gpu_module})")
    if args.launcher:
        launcher_cmd = build_launcher_cmd()
        launcher_cmd[0] = shutil.which(launcher_cmd[0]) or launcher_cmd[0]
        launcher_code = cargo_retry(launcher_cmd, env, cwd=LAUNCHER_DIR)
        if launcher_code != 0:
            return launcher_code
        built_launcher = launcher_built_exe(env)
        if not built_launcher.is_file():
            raise RuntimeError(f"missing built launcher binary: {built_launcher}")
        installed_launcher = install_launcher(built_launcher, install_dir)
        print(f"Installed {installed_launcher}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
