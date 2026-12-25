#!/usr/bin/env python3
"""Crate layering (#327): workspace dependencies point one way (docs/ARCHITECTURE.md, ADR 0001).

Reads `cargo metadata --no-deps` and fails when a workspace crate depends on a crate of the same or a
higher layer, or when a crate has no layer yet. Prints one line when it passes and
`Cargo.toml:1: crate-layering: ...` lines when it fails.
"""

from __future__ import annotations

import sys

import agent_lint

# Lowest layer first. A crate may depend only on crates of a strictly lower layer, so products
# (library, memory, code) never depend on each other and nothing depends on the binary.
LAYERS: dict[str, int] = {
    "footnote-fellowship": 0,  # Lean routing, serde only
    "footnote-prose-lint": 0,  # prose linter, no dependency at all
    "footnote-sqlcipher-rust": 0,  # SQLCipher crypto patch, no workspace dependency
    "footnote-core": 1,  # state, keys, audit log, safe file access
    "footnote-search": 2,  # schema, keyword and vector search
    "footnote-library": 3,  # products
    "footnote-memory": 3,
    "footnote-code": 3,
    "footnote": 4,  # the binary: command line, MCP server, daemon, hook
}

INSTRUCTION = (
    "Dependencies point one way: fellowship, prose-lint, sqlcipher-rust -> core -> search -> library, memory, code "
    "-> the footnote binary. Move the shared code down into the lower crate (or pass it in as a "
    "parameter or trait) instead of adding an upward or sideways dependency. A new crate gets its "
    "layer in LAYERS (scripts/check_crate_layering.py) and in docs/ARCHITECTURE.md in the same MR. "
    "See docs/ARCHITECTURE.md#crates and docs/adr/0001-repository-structure.md."
)


def find_violations(metadata: dict, layers: dict[str, int] = LAYERS) -> list[str]:
    root = str(agent_lint.ROOT).replace("\\", "/")
    members = {p["name"] for p in metadata["packages"]}
    out: list[str] = []
    for package in metadata["packages"]:
        manifest = package["manifest_path"].replace("\\", "/")
        manifest = manifest[len(root) + 1 :] if manifest.startswith(root + "/") else manifest
        name = package["name"]
        if name not in layers:
            out.append(f"{manifest}:1: crate-layering: {name} has no layer in LAYERS")
            continue
        for dep in package["dependencies"]:
            target = dep["name"]
            if target not in members:
                continue
            if target not in layers:
                continue  # reported on its own manifest
            if layers[target] >= layers[name]:
                kind = dep.get("kind") or "normal"
                out.append(
                    f"{manifest}:1: crate-layering: {name} (layer {layers[name]}) depends on "
                    f"{target} (layer {layers[target]}, {kind})"
                )
    return sorted(out)


def main() -> int:
    metadata = agent_lint.cargo_metadata()
    violations = find_violations(metadata)
    return agent_lint.finish(
        "crate-layering", f"ok ({len(metadata['packages'])} crates, {len(set(LAYERS.values()))} layers)", violations, INSTRUCTION
    )


if __name__ == "__main__":
    sys.exit(main())
