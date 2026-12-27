#!/usr/bin/env python3
"""Classify changed files against a base ref into Footnote check.sh gate tiers.

Modes:
  docs           Top-level *.md and docs/** that nothing compiles or checks (rules/ and skills/ are compiled code).
  release-prep   Version-only manifest/lockfile bumps plus CHANGELOG.md / wiki / top-level docs.
  python-only    Python scripts, tools/, bench/, and docs (no Rust, Launcher, or gate config).
  launcher-only  apps/launcher/, site/, scripts/lint_launcher*, and docs.
  rust-scoped    Rust/crate/rules/skills changes with scoped alternate-feature clippy and optional aux/encryption.
  full           Full workspace matrix (default fail-closed fallback).
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
from _common import is_docs_only, is_python_checked_doc, norm_path as _norm, rust_input_package  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent

RELEASE_PREP_MANIFESTS = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "apps/launcher/package.json",
        "apps/launcher/package-lock.json",
        "apps/launcher/src-tauri/Cargo.toml",
        "apps/launcher/src-tauri/Cargo.lock",
        "apps/launcher/src-tauri/tauri.conf.json",
    }
)

FOOTNOTE_CRATES = frozenset(
    {
        "footnote",
        "footnote-code",
        "footnote-core",
        "footnote-fellowship",
        "footnote-library",
        "footnote-memory",
        "footnote-prose-lint",
        "footnote-search",
        "footnote-sqlcipher-rust",
        "footnote-launcher",
    }
)

CRATE_DIR_TO_PACKAGE = {
    "core": "footnote-core",
    "search": "footnote-search",
    "library": "footnote-library",
    "memory": "footnote-memory",
    "code": "footnote-code",
    "fellowship": "footnote-fellowship",
    "prose-lint": "footnote-prose-lint",
    "sqlcipher-rust": "footnote-sqlcipher-rust",
}

# The `-p footnote` alternate-feature clippy passes of rust-scoped mode ("none" is --no-default-features alone).
ALT_FEATURE_PASSES = ("library", "memory", "code", "none")

# The passes that compile each crate, from the dependency graph in the manifests (test_gate_scope checks it against them).
CRATE_ALT_PASSES: dict[str, tuple[str, ...]] = {
    "core": ALT_FEATURE_PASSES,
    "search": ALT_FEATURE_PASSES,
    "fellowship": ALT_FEATURE_PASSES,
    "prose-lint": ALT_FEATURE_PASSES,
    "library": ("library",),
    "memory": ("memory",),
    "code": ("code",),
    "sqlcipher-rust": (),
}

# Paths the root package's release build never reads (besides Rust tests and docs).
OUTSIDE_RELEASE_BUILD_PREFIXES = ("apps/launcher/", "site/", "scripts/lint_launcher")

# Root-crate sources the Launcher's tests read with include_str! (the daemon.rs side is in _common.RUST_INPUTS).
LAUNCHER_READS_ROOT_SOURCES = frozenset({"src/app.rs"})

FORCE_FULL_EXACT = frozenset(
    {
        "scripts/_common.py",
        "scripts/check.sh",
        "scripts/gate_scope.py",
        "scripts/pre_push.py",
        "scripts/lint-baseline.json",
        ".gitlab-ci.yml",
        "dist-workspace.toml",
        # Read by every crate's clippy that has no clippy.toml of its own, and by build scripts.
        "clippy.toml",
        "build.rs",
    }
)

FORCE_FULL_PREFIXES = (".githooks/", ".cargo/")

DIFF_HEADER_PREFIXES = (
    "diff ",
    "index ",
    "--- ",
    "+++ ",
    "@@ ",
    "new file ",
    "deleted file ",
    "old mode ",
    "new mode ",
    "similarity ",
    "rename ",
    "\\ No newline",
)

TOML_VERSION_RE = re.compile(r'^version = "\d+\.\d+\.\d+"$')
JSON_VERSION_RE = re.compile(r'^\s*"version":\s*"\d+\.\d+\.\d+",?\s*$')
LOCK_NAME_RE = re.compile(r'^\s*name = "([^"]+)"\s*$')
TOML_SECTION_RE = re.compile(r'^\s*\[([^\]]+)\]\s*$')


def _is_prose(path: str) -> bool:
    """True when the Rust build and tests never read `path`: docs, including those the Python checks read."""
    return is_docs_only([path]) or is_python_checked_doc(path)


def _is_release_prep_doc(path: str) -> bool:
    if rust_input_package(path) is not None:
        return False
    return (
        path == "CHANGELOG.md"
        or path.startswith("docs/wiki/")
        or (path.startswith("docs/") and "/" not in path[5:] and path.endswith(".md"))
        or ("/" not in path and path.endswith(".md"))
    )


def is_release_prep_paths(paths: list[str]) -> bool:
    """True when every path is a release version manifest/lockfile or release doc."""
    normed = [_norm(p) for p in paths]
    if not normed:
        return False
    has_manifest_or_changelog = any(p in RELEASE_PREP_MANIFESTS or p == "CHANGELOG.md" for p in normed)
    return has_manifest_or_changelog and all(p in RELEASE_PREP_MANIFESTS or _is_release_prep_doc(p) for p in normed)


def is_version_only_manifest_diff(path: str, diff_lines: list[str]) -> bool:
    """Fail-closed check that every added/removed diff line is strictly a semver version bump."""
    normed = _norm(path)
    if normed not in RELEASE_PREP_MANIFESTS:
        return False

    is_json = normed.endswith(".json")
    is_lock = normed.endswith("Cargo.lock")
    is_cargo_toml = normed.endswith("Cargo.toml")
    is_package_lock = normed == "apps/launcher/package-lock.json"
    changed_count = 0
    current_lock_pkg: str | None = None
    current_section: str | None = None
    json_root = False
    json_packages = False
    json_root_package = False

    for raw in diff_lines:
        line = raw.rstrip("\r\n")
        if any(line.startswith(prefix) for prefix in DIFF_HEADER_PREFIXES):
            if line.startswith("@@ "):
                current_lock_pkg = None
                current_section = None
                json_root = False
                json_packages = False
                json_root_package = False
            continue
        if not line:
            continue
        prefix = line[0]
        body = line[1:]

        if prefix == " ":
            if is_package_lock:
                if body == "{":
                    json_root = True
                elif body == '  "packages": {':
                    json_packages = True
                elif body == '    "": {' and json_packages:
                    json_root_package = True
                elif body.startswith('    "') and body.endswith('{'):
                    json_root_package = False
                elif body == '  },':
                    json_packages = False
                    json_root_package = False
            elif is_lock:
                m_name = LOCK_NAME_RE.match(body)
                if m_name:
                    current_lock_pkg = m_name.group(1)
            elif is_cargo_toml:
                m_sec = TOML_SECTION_RE.match(body)
                if m_sec:
                    current_section = m_sec.group(1).strip()
            continue

        if prefix not in ("+", "-"):
            return False

        changed_count += 1
        if is_json:
            if not JSON_VERSION_RE.fullmatch(body):
                return False
            if is_package_lock and not (
                (body.startswith('  "version"') and json_root)
                or (body.startswith('      "version"') and json_root_package)
            ):
                return False
        else:
            if not TOML_VERSION_RE.fullmatch(body):
                return False
            if is_lock and current_lock_pkg not in FOOTNOTE_CRATES:
                return False
            if is_cargo_toml and current_section not in ("workspace.package", "package"):
                return False

    return changed_count > 0


def is_python_only(paths: list[str]) -> bool:
    """True when every path is a Python script, tools/, bench/, code_mode_bench/, or docs."""
    normed = [_norm(p) for p in paths]
    if not normed or is_docs_only(normed):
        return False
    for p in normed:
        if p in FORCE_FULL_EXACT or p.startswith(FORCE_FULL_PREFIXES) or rust_input_package(p) is not None:
            return False
        if (
            (p.startswith("scripts/") and p.endswith(".py"))
            or p.startswith("scripts/code_mode_bench/")
            or p.startswith("tools/")
            or p.startswith("bench/")
            or _is_prose(p)
        ):
            if p.endswith((".rs", ".toml", ".lock", ".js", ".mjs", ".jsx", ".ts", ".tsx", ".css", ".html")):
                return False
            continue
        return False
    return True


def is_launcher_only(paths: list[str]) -> bool:
    """True when every path is under apps/launcher/, site/, scripts/lint_launcher*, or docs."""
    normed = [_norm(p) for p in paths]
    if not normed:
        return False
    has_ui = False
    for p in normed:
        if rust_input_package(p) is not None:
            return False
        if p.startswith(("apps/launcher/", "site/", "scripts/lint_launcher")):
            has_ui = True
        elif is_docs_only([p]) or p.startswith("docs/wiki/"):  # launcher-only runs check_wiki.py
            continue
        else:
            return False
    return has_ui


def _is_launcher_changed(paths: list[str]) -> bool:
    return any(
        p.startswith(("apps/launcher/", "site/", "scripts/lint_launcher"))
        or p == "scripts/lint-baseline.json"
        or p in LAUNCHER_READS_ROOT_SOURCES
        for p in paths
    )


def needs_encryption(paths: list[str]) -> bool:
    """True when encryption-gated crates, root code, or build manifests changed."""
    normed = [_norm(p) for p in paths]
    for p in normed:
        if p in ("Cargo.toml", "Cargo.lock", "scripts/check.sh", "tests/sqlcipher_rust.rs", "tests/personal_cli.rs"):
            return True
        if p.startswith(("src/", "crates/core/", "crates/search/", "crates/memory/", "crates/sqlcipher-rust/", "rules/", "skills/")):
            return True
    return False


def needs_ffi(paths: list[str]) -> bool:
    """True when a crate behind a C ABI changed (both sit outside the workspace), or its host side in footnote-search."""
    return any(
        p in ("Cargo.toml", "Cargo.lock") or p.startswith(("crates/gguf-runtime/", "crates/lang-cpp/", "crates/search/"))
        for p in map(_norm, paths)
    )


def needs_llama(paths: list[str]) -> bool:
    """True when code with `llama` / `gpu-module` cfgs, or a crate it builds on, may have changed."""
    return any(
        p in ("Cargo.toml", "Cargo.lock") or p.startswith(("src/", "tests/", "crates/core/", "crates/search/"))
        for p in map(_norm, paths)
    )


def _is_rust_test_only_path(path: str) -> bool:
    if path.startswith("tests/"):
        return True
    parts = path.split("/")
    return len(parts) >= 4 and parts[0] == "crates" and parts[2] == "tests"


def needs_release_check(paths: list[str]) -> bool:
    """True unless every non-doc change is a Rust test, a Python script or a Launcher/site file."""
    normed = [_norm(p) for p in paths]
    return any(
        not (
            _is_rust_test_only_path(p)
            or p.startswith(OUTSIDE_RELEASE_BUILD_PREFIXES)
            or (p.startswith("scripts/") and p.endswith(".py"))
        )
        for p in normed
        if not _is_prose(p)
    )


def alt_feature_passes(paths: list[str]) -> list[str]:
    """The alternate-feature clippy passes whose compile inputs the change can reach.

    Fail-closed: every pass runs unless each non-doc path is under src/ or tests/ of a known crate. `-p footnote` never
    compiles a dependency's tests/.
    """
    non_doc = [p for p in map(_norm, paths) if not _is_prose(p)]
    if not non_doc:
        return list(ALT_FEATURE_PASSES)
    selected: set[str] = set()
    for p in non_doc:
        parts = p.split("/")
        if len(parts) < 4 or parts[0] != "crates" or parts[1] not in CRATE_ALT_PASSES or parts[2] not in ("src", "tests"):
            return list(ALT_FEATURE_PASSES)
        if parts[2] == "src":
            selected.update(CRATE_ALT_PASSES[parts[1]])
    return [name for name in ALT_FEATURE_PASSES if name in selected]


def changed_rust_packages(paths: list[str]) -> list[str]:
    """Map changed paths to workspace Cargo package names for T0 --fast dev checks."""
    pkgs: set[str] = set()
    for raw in paths:
        p = _norm(raw)
        if (owner := rust_input_package(p)) is not None:
            pkgs.add(owner)
        elif p.startswith("crates/"):
            parts = p.split("/")
            if len(parts) >= 2 and parts[1] in CRATE_DIR_TO_PACKAGE:
                pkgs.add(CRATE_DIR_TO_PACKAGE[parts[1]])
        elif p.startswith(("src/", "tests/", "rules/", "skills/")):
            pkgs.add("footnote")
    return sorted(pkgs)


def classify(paths: list[str], manifest_diffs: dict[str, list[str]] | None = None) -> dict[str, object]:
    """Classify changed paths into a gate plan dict."""
    normed = sorted({_norm(p) for p in paths if _norm(p)})
    if not normed:
        return {
            "mode": "full",
            "run_rust": True,
            "run_launcher": True,
            "run_encryption": True,
            "run_release_check": True,
            "run_python": True,
            "run_ffi": True,
            "run_llama": True,
            "alt_features": list(ALT_FEATURE_PASSES),
            "changed_packages": [],
        }

    if is_docs_only(normed):
        return {
            "mode": "docs",
            "run_rust": False,
            "run_launcher": False,
            "run_encryption": False,
            "run_release_check": False,
            "run_python": False,
            "run_ffi": False,
            "run_llama": False,
            "alt_features": [],
            "changed_packages": [],
        }

    if is_release_prep_paths(normed):
        manifests_touched = [p for p in normed if p in RELEASE_PREP_MANIFESTS]
        if manifest_diffs is not None and all(
            p in manifest_diffs and is_version_only_manifest_diff(p, manifest_diffs[p]) for p in manifests_touched
        ):
            return {
                "mode": "release-prep",
                "run_rust": False,
                "run_launcher": False,
                "run_encryption": False,
                "run_release_check": False,
                "run_python": False,
                "run_ffi": False,
                "run_llama": False,
                "alt_features": [],
                "changed_packages": [],
            }

    if any(p in FORCE_FULL_EXACT or p.startswith(FORCE_FULL_PREFIXES) or p in ("Cargo.toml", "Cargo.lock", "apps/launcher/package-lock.json") for p in normed):
        return {
            "mode": "full",
            "run_rust": True,
            "run_launcher": True,
            "run_encryption": True,
            "run_release_check": True,
            "run_python": True,
            "run_ffi": True,
            "run_llama": True,
            "alt_features": list(ALT_FEATURE_PASSES),
            "changed_packages": changed_rust_packages(normed),
        }

    if is_python_only(normed):
        return {
            "mode": "python-only",
            "run_rust": False,
            "run_launcher": False,
            "run_encryption": False,
            "run_release_check": False,
            "run_python": True,
            "run_ffi": False,
            "run_llama": False,
            "alt_features": [],
            "changed_packages": [],
        }

    if is_launcher_only(normed):
        return {
            "mode": "launcher-only",
            "run_rust": False,
            "run_launcher": True,
            "run_encryption": False,
            "run_release_check": False,
            "run_python": False,
            "run_ffi": False,
            "run_llama": False,
            "alt_features": [],
            "changed_packages": [],
        }

    return {
        "mode": "rust-scoped",
        "run_rust": True,
        "run_launcher": _is_launcher_changed(normed),
        "run_encryption": needs_encryption(normed),
        "run_release_check": needs_release_check(normed),
        "run_python": True,
        "run_ffi": needs_ffi(normed),
        "run_llama": needs_llama(normed),
        "alt_features": alt_feature_passes(normed),
        "changed_packages": changed_rust_packages(normed),
    }


def _git(cwd: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return _common.git(*args, cwd=cwd, timeout=30)


def manifest_diff_lines(cwd: Path, *revs: str, path: str) -> list[str] | None:
    """The -U3 diff of one manifest, as classify() reads it; None when git fails."""
    d = _git(cwd, "diff", "-U3", "--no-renames", *revs, "--", path)
    return d.stdout.splitlines() if d.returncode == 0 else None


def detect_from_git(root: Path = ROOT, base: str = "origin/main") -> dict[str, object]:
    """Compute changed files and manifest diffs against merge-base(base, HEAD)."""
    mb = _git(root, "merge-base", base, "HEAD")
    if mb.returncode != 0 or not mb.stdout.strip():
        return classify([])
    merge_base = mb.stdout.strip()

    diff_names = _git(root, "diff", "--name-only", "--no-renames", "-z", merge_base)
    untracked = _git(root, "ls-files", "--others", "--exclude-standard", "-z")
    if diff_names.returncode != 0 or untracked.returncode != 0:
        return classify([])

    tracked_paths = [p for p in diff_names.stdout.split("\0") if p]
    untracked_paths = [p for p in untracked.stdout.split("\0") if p]
    paths = sorted({_norm(p) for p in tracked_paths + untracked_paths if _norm(p)})
    if not paths:
        return classify([])

    untracked_set = {_norm(p) for p in untracked_paths}
    manifest_diffs: dict[str, list[str]] = {}
    for p in paths:
        if p in RELEASE_PREP_MANIFESTS:
            if p in untracked_set:
                manifest_diffs[p] = []
                continue
            lines = manifest_diff_lines(root, merge_base, path=p)
            if lines is None:
                return classify([])
            manifest_diffs[p] = lines

    return classify(paths, manifest_diffs=manifest_diffs)


def format_shell_env(plan: dict[str, object]) -> str:
    """Emit shell-safe KEY=VALUE assignments for scripts/check.sh."""
    pkgs = ",".join(str(p) for p in plan["changed_packages"])  # type: ignore[union-attr]
    alts = ",".join(str(p) for p in plan["alt_features"])  # type: ignore[union-attr]
    lines = [
        f"MODE={plan['mode']}",
        f"RUN_RUST={1 if plan['run_rust'] else 0}",
        f"RUN_LAUNCHER={1 if plan['run_launcher'] else 0}",
        f"RUN_ENCRYPTION={1 if plan['run_encryption'] else 0}",
        f"RUN_RELEASE_CHECK={1 if plan['run_release_check'] else 0}",
        f"RUN_PYTHON={1 if plan['run_python'] else 0}",
        f"RUN_FFI={1 if plan['run_ffi'] else 0}",
        f"RUN_LLAMA={1 if plan['run_llama'] else 0}",
        f"ALT_FEATURES={alts}",
        f"CHANGED_PACKAGES={pkgs}",
    ]
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", default="origin/main", help="Base ref for merge-base diff (default: origin/main)")
    parser.add_argument("--json", action="store_true", help="Print JSON classification")
    args = parser.parse_args(argv)

    plan = detect_from_git(ROOT, base=args.base)
    if args.json:
        print(json.dumps(plan, indent=2))
    else:
        sys.stdout.buffer.write(format_shell_env(plan).encode("utf-8"))
        sys.stdout.buffer.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
