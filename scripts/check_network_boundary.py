#!/usr/bin/env python3
"""Local-first network boundary (#327): only the allowlisted crates may depend on a network crate.

Reads `cargo metadata --no-deps` (offline, ~30 ms) and fails when a workspace crate outside
ALLOWED_CRATES declares a normal, build or dev dependency on an HTTP/WebSocket/socket client or
server crate. Prints one line when it passes and `Cargo.toml: crate: dependency` when it fails.
"""

from __future__ import annotations

import sys

import agent_lint

# footnote-library fetches documentation (crates/library/src/crawl.rs); the root binary `footnote`
# downloads models and bundles (src/models.rs, src/bundle.rs). Nothing else reaches the network.
ALLOWED_CRATES: frozenset[str] = frozenset({"footnote-library", "footnote"})

NETWORK_CRATES: frozenset[str] = frozenset(
    {
        "ureq", "reqwest", "hyper", "hyper-util", "h2", "tokio-tungstenite", "tungstenite",
        "async-tungstenite", "websocket", "surf", "isahc", "curl", "curl-sys", "attohttpc",
        "minreq", "awc", "actix-web", "axum", "warp", "rocket", "tiny_http", "httparse",
        "native-tls", "openssl", "rustls", "http-client", "ehttp", "nyquest", "trillium",
        # TLS glue, HTTP/3 and RPC stacks, and low-level HTTP parsers that only a network client needs (#766).
        "hyper-rustls", "hyper-tls", "tokio-rustls", "tokio-native-tls", "ureq-proto", "openssl-sys",
        "quinn", "h3", "tonic", "soketto", "reqwest-middleware", "http-types", "httpdate",
    }
)

# Crates whose build script may download prebuilt binaries: ort-sys fetches ONNX Runtime when its `download-binaries`
# feature is on. footnote-search is the only crate that depends on ort; a download at build time is a network access too.
BUILD_DOWNLOAD_FEATURES: dict[str, str] = {"ort": "download-binaries"}
BUILD_DOWNLOAD_ALLOWED: frozenset[str] = frozenset({"footnote-search"})

INSTRUCTION = (
    "Footnote is local-first: only footnote-library (documentation crawl) and the footnote binary "
    "(model and bundle downloads) may reach the network. Put the code that needs the network in one "
    "of them behind its feature flag, or pass the fetched bytes in as a parameter. To allow a new "
    "crate, change ALLOWED_CRATES in scripts/check_network_boundary.py in the same MR as an ADR. "
    "See docs/RUST-RULES.md#network-boundary and docs/adr/0001-repository-structure.md."
)


def find_violations(metadata: dict) -> list[str]:
    root = str(agent_lint.ROOT).replace("\\", "/")
    out: list[str] = []
    for package in metadata["packages"]:
        if package["name"] in ALLOWED_CRATES:
            continue
        manifest = package["manifest_path"].replace("\\", "/")
        manifest = manifest[len(root) + 1 :] if manifest.startswith(root + "/") else manifest
        for dep in package["dependencies"]:
            feature = BUILD_DOWNLOAD_FEATURES.get(dep["name"])
            if feature in (dep.get("features") or []) and package["name"] not in BUILD_DOWNLOAD_ALLOWED:
                out.append(f"{manifest}:1: network-boundary: {package['name']} enables {dep['name']}/{feature} (build-time download)")
            if dep["name"] in NETWORK_CRATES:
                kind = dep.get("kind") or "normal"
                out.append(f"{manifest}:1: network-boundary: {package['name']} depends on {dep['name']} ({kind})")
    return sorted(out)


def main() -> int:
    metadata = agent_lint.cargo_metadata()
    violations = find_violations(metadata)
    checked = len(metadata["packages"])
    return agent_lint.finish(
        "network-boundary", f"ok ({checked} crates, {len(ALLOWED_CRATES)} allowed to use the network)", violations, INSTRUCTION
    )


if __name__ == "__main__":
    sys.exit(main())
