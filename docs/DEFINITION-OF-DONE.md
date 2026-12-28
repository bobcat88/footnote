# Definition of done

Every user story in GitLab issues is done when the shared list below and the
story's own acceptance criteria both hold. A story that cannot meet a line says why in its MR; only a maintainer waives a line.

## Shared, every story

1. **One branch, one MR**, Conventional Commit title of at most 60 characters, merged by squash, branch deleted locally and on
   GitLab. The MR body says what changed, how it was checked, what was not checked, and includes a single plain-language `**User gain:**` line stating the concrete value over the previous baseline without technical jargon (repeated in the closing / merge summary).
2. **Local checks pass**: `cargo fmt --all --check`, plus the nested workspaces (`cargo fmt --manifest-path apps/launcher/src-tauri/Cargo.toml --check`, `cargo fmt --manifest-path crates/gguf-runtime/Cargo.toml --check`, `cargo fmt --manifest-path crates/lang-cpp/Cargo.toml --check`); clippy `-D warnings` on the CI feature sets (default,
   library, memory, code, llama), plus `encryption` when touched; `python scripts/check_repo_hygiene.py --strict`; `python scripts/check-commits.py`; and workspace tests via `scripts/check.sh` (which matches CI's `-- --include-ignored` coverage while gating heavy microbenchmarks behind `FOOTNOTE_RUN_BENCHES=1`).
3. **A test that fails without the change** (for a fix, shown failing first). Tests never write to the real state folder.
4. **Dependencies:** a new crate or package gets a security review (real upstream, code read, install hooks and build scripts
   checked) and passes `python scripts/third_party.py --check`.
5. **Docs follow the code:** README and the user wiki ([`docs/wiki/`](wiki/README.md)) for anything a user sees, the roadmap entry,
   design notes for a decision. A release tag fails while a wiki page is a draft or a stub.
6. **Installed:** the engine binary is rebuilt and installed (old one renamed `footnote.exe.replaced-<time>`) when the engine changed. On Windows, use `python scripts/install_local.py` so `--features gpu-module` and post-install `footnote status` verification are preserved.
7. **The issue is closed by its MR** ("Closes #N"), with what is left as new issues, never as silent leftovers.

## Extra, by kind of story

| Kind | Also required |
|---|---|
| Screen or UI | UI gates G1 to G8 on 1920×1080 screenshots, every state (data, empty, error, loading), 0 console errors, keyboard and screen-reader labels, reduced motion; the independent critic before the epic closes |
| Quality claim (search, recall, OCR…) | Decision rule written and committed before any result; adoption only on held-out data; the result recorded in `BENCHMARKS.md`, failures included |
| Speed claim | Measured on an explicit idle machine, with the method recorded |
| Personal data | Nothing read, ingested or moved without explicit user confirmation for that step; nothing written outside the state folder; encrypted where the plan says so |
| Security or privacy | Threat model updated; secrets never stored in plain text or logged |
| Platform | Windows checked; Linux and macOS either checked or listed as open in the MR |
