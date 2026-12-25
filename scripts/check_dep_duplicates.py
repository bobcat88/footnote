#!/usr/bin/env python3
"""Duplicate-version budget (#967): how many extra versions of a crate each Cargo.lock may hold.

Reads the engine's and the Launcher's Cargo.lock (no cargo call, no network, nothing written) and counts,
per crate name, the versions beyond the first. A crate over its budget fails; so does a crate under it,
until BUDGET is lowered, so the numbers only go down. The count covers every platform in the lockfile, not
only what one target links: `cargo tree -d --target <triple>` shows that.
"""

from __future__ import annotations

import sys
import tomllib
from pathlib import Path

import agent_lint

# Extra versions per crate: 1 means two versions. A crate that is not listed may have one version only.
BUDGET: dict[str, dict[str, int]] = {
    "Cargo.lock": {
        "base64": 1,  # tokenizers 0.23 (held, #713)
        "darling": 1,  # tokenizers 0.23 (held, #713)
        "darling_core": 1,
        "darling_macro": 1,
        "getrandom": 2,  # ring 0.17; tokenizers 0.23
        "r-efi": 1,  # getrandom, UEFI only
        "syn": 1,  # proc macros still on syn 2
        "windows-link": 1,  # jni, Android only
        "windows-sys": 2,  # fs4 (tantivy); ring, ARM64 Windows only
    },
    "apps/launcher/src-tauri/Cargo.lock": {
        "base64": 1,  # swift-rs, Apple only
        "getrandom": 1,  # tauri
        "jni-sys": 1,  # ndk and jni, Android only
        "miniz_oxide": 1,  # png
        "r-efi": 1,  # getrandom, UEFI only
        "syn": 1,  # proc macros still on syn 2
        "system-deps": 1,  # soup3-sys, Linux only
        "thiserror": 1,  # ndk and jni, Android only
        "thiserror-impl": 1,
        "windows-link": 1,  # windows-sys 0.101
        "windows-sys": 2,  # async-signal and polling, not in Windows builds; jni, Android only
    },
}

INSTRUCTION = (
    "Align the versions: `cargo tree -i <crate>@<version> --target all` names who pulls each one, and "
    "`cargo update -p <crate>@<version> --precise <other>` moves it when the requirement allows. Raise BUDGET in "
    "scripts/check_dep_duplicates.py only when upstream forces the extra version, and say which crate does."
)


def versions_by_name(lock_text: str) -> dict[str, list[str]]:
    """Crates with more than one version in a Cargo.lock, with their versions."""
    found: dict[str, set[str]] = {}
    for package in tomllib.loads(lock_text).get("package", []):
        found.setdefault(package["name"], set()).add(package["version"])
    return {name: sorted(versions) for name, versions in sorted(found.items()) if len(versions) > 1}


def compare(lock: str, duplicates: dict[str, list[str]], budget: dict[str, int]) -> tuple[list[str], list[str]]:
    """Return (errors, stale): crates over their budget, and budgets that can be lowered."""
    errors = [
        f"{lock}:1: dep-duplicates: {name} has {len(versions) - 1} extra version(s), "
        f"budget {budget.get(name, 0)}: {', '.join(versions)}"
        for name, versions in duplicates.items()
        if len(versions) - 1 > budget.get(name, 0)
    ]
    stale = []
    for name, allowed in sorted(budget.items()):
        extra = len(duplicates.get(name, [""])) - 1
        if extra < allowed:
            stale.append(f"{lock}:1: dep-duplicates: {name} budget {allowed}, now {extra}; lower it in BUDGET")
    return errors, stale


def main(root: Path = agent_lint.ROOT) -> int:
    errors: list[str] = []
    stale: list[str] = []
    counts = []
    for lock, budget in BUDGET.items():
        duplicates = versions_by_name((root / lock).read_text(encoding="utf-8"))
        over, under = compare(lock, duplicates, budget)
        errors += over
        stale += under
        extra = sum(len(versions) - 1 for versions in duplicates.values())
        counts.append(f"{lock}: {len(duplicates)} crates, {extra} extra versions")
    return agent_lint.finish("dep-duplicates", f"ok ({'; '.join(counts)})", errors, INSTRUCTION, stale)


if __name__ == "__main__":
    sys.exit(main())
