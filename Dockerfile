# syntax=docker/dockerfile:1.7

# Footnote in a hardened Linux container, for hosts that cannot run local builds
# (Windows Smart App Control / WDAC blocks Cargo build scripts: os error 4551), for one person's agents.
#
# Built and run by compose.yaml (`docker compose up -d`, DOCKER.md). One-shot use, as in scripts/docker-smoke.sh:
#   docker run --rm --network none --read-only --tmpfs /tmp:rw,noexec,nosuid,size=64m --cap-drop=ALL \
#     --security-opt=no-new-privileges:true -v footnote-state:/state -v "$PWD:/workspace:ro" footnote:local status
#
# Base images are pinned by digest (Dependabot refreshes them).

# trixie (glibc 2.41, GCC 14): the static ONNX Runtime that ort-sys downloads
# fails to link on bookworm (undefined __isoc23_strtoll).
FROM rust:1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS build

# Pin Rust 1.101.0 via preinstalled rustup until Docker Hub publishes rust:1.101.0-trixie (#1000).
ARG RUST_VERSION=1.101.0
RUN rustup toolchain install --profile minimal "${RUST_VERSION}" && \
    rustup default "${RUST_VERSION}"

ARG CARGO_FEATURES=""

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY crates crates
# Embedded at compile time (include_str!): the Lean B session rules and the extraction helper.
COPY rules rules
COPY tools/extract.py tools/extract.py

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/root/.cache/ort.pyke.io,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    set -eu; \
    if [ -n "${CARGO_FEATURES}" ]; then \
        cargo build --locked --release --bin footnote --features "${CARGO_FEATURES}"; \
    else \
        cargo build --locked --release --bin footnote; \
    fi; \
    cp target/release/footnote /usr/local/bin/footnote

FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2

LABEL org.opencontainers.image.title="Footnote" \
      org.opencontainers.image.description="Local, read-only memory, document retrieval, code graph, and token-lean tooling for AI coding agents" \
      org.opencontainers.image.source="https://gitlab.com/johanproust/footnote" \
      org.opencontainers.image.licenses="Apache-2.0"

# Runtime dependencies: TLS roots and OpenSSL for `models install` / `docs add`; git for repository scope detection
# (`footnote hook`) and project git status (`footnote projects`). No curl/wget or other network utilities.
#
# Git ownership trust (`safe.directory`) covers only the workspace mount points, never `*`. Mounted repositories
# belong to another UID, so git would refuse them otherwise. Footnote's git queries turn off `core.fsmonitor`
# and skip `status` for a repository that defines its own filter driver, so a repository's `.git/config`
# cannot start a program next to the state volume.
# Workspace mount points stay root-owned: the footnote user only reads them.
RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates git libgomp1 libssl3t64; \
    rm -rf /var/lib/apt/lists/*; \
    for d in /workspace /workspaces; do \
        git config --system --add safe.directory "${d}"; \
        git config --system --add safe.directory "${d}/*"; \
    done; \
    groupadd --gid 10001 --system footnote; \
    useradd --uid 10001 --gid 10001 --system --home-dir /home/footnote --create-home --shell /usr/sbin/nologin footnote; \
    install -d -m 0700 -o 10001 -g 10001 /state; \
    install -d -m 0755 /workspace /workspaces

COPY --from=build --chmod=0755 /usr/local/bin/footnote /usr/local/bin/footnote
COPY --chmod=0644 LICENSE NOTICE THIRD-PARTY-NOTICES.md /usr/share/doc/footnote/

# Memory DB, indexes and downloaded models all live here: mount a named volume on it.
ENV HOME=/home/footnote \
    FOOTNOTE_STATE_DIR=/state \
    TMPDIR=/tmp

VOLUME ["/state"]
WORKDIR /workspace

USER 10001:10001

ENTRYPOINT ["footnote"]
CMD ["--help"]
