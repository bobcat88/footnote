# Contributing

Thanks for looking. Footnote is small on purpose, and every claim in it has a receipt, so the rules are about evidence.

## Run the checks

`bash scripts/check.sh` runs every check (formatting, clippy for each feature set, tests, launcher and site checks); the pre-push hook runs it, and GitLab CI does not repeat it ([ADR 0002](docs/adr/0002-local-checks-before-push.md), [ADR 0013](docs/adr/0013-gitlab-ci-and-releases.md)). Piece by piece:

```bash
cargo fmt --check
cargo fmt --manifest-path apps/launcher/src-tauri/Cargo.toml --check
cargo fmt --manifest-path crates/gguf-runtime/Cargo.toml --check
cargo fmt --manifest-path crates/lang-cpp/Cargo.toml --check
cargo clippy --all-targets
cargo test                        # passes on a fresh checkout; tests needing models, .venv or indexers skip and say why
python scripts/setup_tests.py     # prepares all of it: .venv, the test models, and reports the code indexers on PATH
```

All three must pass. Tests that need a model are in `tests/hybrid*.rs`; they use the models under `artifacts/models/`.

### Agent lint rules

`scripts/check.sh` starts with small custom checks (each under a second, stdlib only) for the mistakes agents repeat: dropped results on writes, `unsafe` without `// SAFETY:`, unchecked indexing and arithmetic in the SCIP, PDF and Office parsers, a network crate outside `footnote-library` and `footnote`, a crate dependency against the layering of [ADR 0001](docs/adr/0001-repository-structure.md), blind `except` / `shell=True` / missing timeouts in Python scripts, and Launcher JavaScript that mocks modules, lacks a colocated test, misnames a component or writes a raw color or size. A failure names the `file:line`, what to write instead and the section of [docs/RUST-RULES.md](docs/RUST-RULES.md#6-agent-directing-lint-rules) that explains it. Rules that existing code still breaks are ratcheted: today's count per file is in `scripts/lint-baseline.json` and only goes down (`--update-baseline` after you fix some; never raise it). Run one directly: `python scripts/lint_rust_rules.py`, `python scripts/check_network_boundary.py`, `node scripts/lint_launcher.mjs`.

### Where tests live

`python scripts/check_repo_hygiene.py --strict` fails a test outside the place `scripts/check.sh` runs it from:

| Tests for | Live in | Run by |
|---|---|---|
| Rust units | a `#[cfg(test)] mod tests` (or a sibling `tests.rs` / `*_tests.rs`) under `src/` | `cargo test` |
| Rust integration | `tests/` (root binary) or `crates/<name>/tests/` | `cargo test` |
| Python scripts | `scripts/test_*.py`, directly in `scripts/` (unittest discovery does not enter subfolders) | `unittest discover` |
| Launcher logic and components | `apps/launcher/src/<module>.test.js` / `.test.jsx`, next to the module | `node --test`, `vitest` |
| Node scripts | `scripts/<name>.test.mjs` | `node --test` |
| Test data | `tests/fixtures/` | read by the tests |

`skills/` ships its own packages and keeps its own layout.

## Build and install a local release binary

The engine links no llama.cpp (#458). GGUF models such as `jina-v5-nano` run on the optional GGUF runtime
(`crates/gguf-runtime`: llama.cpp behind a small versioned C ABI), a signed plugin the engine loads from
`<state dir>/plugins/gguf-runtime/` only after it has checked every file. Release builds include the loader
(`--features llama`, see `dist-workspace.toml`); the runtime itself is downloaded with consent:
`footnote plugins install gguf-runtime --yes`, or `footnote models install jina-v5-nano --yes`, which offers it first. A build
without the loader, or an installation without the runtime, cannot load GGUF models: recall falls back to keywords and new
memories get no vectors. The default ONNX models need neither.

- **Engine** (no CMake needed): `cargo build --release --features llama` (Windows installer: `--features gpu-module`), then
  `footnote update --from <target>/release/footnote[.exe]`. `python scripts/install_local.py` does both on Windows.
- **GGUF runtime** (needs CMake, libclang (LLVM) and the C++ build tools; on Windows a short target folder keeps llama.cpp's build
  paths under the Windows limit, #506): it has its own lockfile, outside the workspace.

  ```powershell
  $env:MSBUILDDISABLENODEREUSE = "1"; $env:CARGO_TARGET_DIR = "C:\t\fn"
  cargo build --release --locked --manifest-path crates/gguf-runtime/Cargo.toml
  ```

  A local build has no published runtime of its version. `python scripts/install_local.py --gguf-runtime` builds it and places
  it in the state folder with an install receipt, for your own machine (source `local-build`, no release signature). On Linux,
  create `<target>/release/build/deps` first: llama-cpp-sys-2 0.1.161 hard-links its libraries there.
- **Runtime files:** `footnote_gguf.dll` (`libfootnote_gguf.so`), `llama`, `ggml`, `ggml-base` and one `ggml-cpu-<variant>`
  module, the one ggml would choose for the processor (`footnote plugins list` names it). `llama-common` is not used.
- **Check:** `FOOTNOTE_GGUF_RUNTIME_DIR=<folder with the runtime build's files> cargo test -p footnote-search --features llama
  --test search_crate_suite gguf_runtime::` installs that runtime in a test state folder and embeds with a tiny BERT model written by the test.

`footnote update --from` warns when the new binary has no GGUF loader while Memory uses a GGUF model, and `footnote models
use` refuses such a model without the runtime. After switching builds, `footnote rebuild-embeddings` gives every memory its
vector.

### Optional: embed documents on the GPU (Windows, Vulkan)

The installer's engine is a `--features gpu-module` build (implies `llama`). ggml's backends are modules loaded at run time by
the GGUF runtime: the one CPU module it installed, and the Vulkan module, `ggml-vulkan.dll` (about 43 MB, its compiled shaders
inside), a separate release asset with its own `.sha256`, used once it sits in `<state dir>\gpu\ggml-vulkan.dll` (#677) and
the GGUF runtime is installed. Without them, or in a build without `gpu-module` (dist's archives, dev builds), documents embed
on the CPU (`#657`; see `BENCHMARKS.md`).

- **What uses it:** only bulk document embedding, that is the docs embedding worker and `footnote rebuild-embeddings`. Queries,
  the daemon and every other command stay on the CPU and never start Vulkan. The discrete GPU with the most free memory is used
  (never an integrated one, never one with less than 1 GiB free). Vectors of the two devices agree to a cosine of 0.999 or more,
  so one index may hold both.
- **Fallback:** no Vulkan loader, no driver, no usable GPU, a failed model load or a failed decode all put embedding back on the
  CPU, with one line on stderr and the reason in `footnote models list` (`embedding_device`) and `footnote status`
  (`embedding_device.last_run`). `FOOTNOTE_EMBED_DEVICE=cpu` forces the CPU.
- **Build:** `crates/gguf-runtime --features vulkan` builds the runtime and the Vulkan module from one ggml, as the installer
  job does (`installer:windows` in `.gitlab-ci.yml`). It needs the Vulkan SDK (`glslc`, headers, `vulkan-1.lib`; set `VULKAN_SDK`),
  Ninja (`CMAKE_GENERATOR=Ninja`), and a short target folder. Ninja avoids MSBuild's `.tlog` path-length crash (`MSB6003`) and
  shader-generator race inside `llama.cpp`'s nested `vulkan-shaders-gen` build.

  ```powershell
  $env:VULKAN_SDK = "C:\VulkanSDK\1.4.363.1"; $env:CARGO_TARGET_DIR = "C:\t\fn"; $env:CMAKE_GENERATOR = "Ninja"
  cargo build --release --locked --manifest-path crates/gguf-runtime/Cargo.toml --features vulkan
  ```

- **Where the files are:** llama-cpp-sys-2 leaves them in its build folder, `target/release/build/llama-cpp-sys-2/<hash>/out/`:
  `bin/` holds `llama.dll`, `ggml.dll` and `ggml-base.dll`, `backends/` the modules; `footnote_gguf.dll` is in
  `target/release/`. Copy `ggml-vulkan.dll` into `<state dir>\gpu\` to run it.
- **Check:** with `FOOTNOTE_GPU_TEST_MODEL` set to a jina-v5-nano folder, the GGUF runtime installed and `ggml-vulkan.dll` in
  `target/test-state/`, `cargo test -p footnote-search --features vulkan --test search_crate_suite gpu_embedding::` compares GPU and CPU vectors (it
  passes without a GPU).


## Changes that touch retrieval

Retrieval quality and speed are measured, not argued. A change to ranking, chunking, models, fusion or storage needs:

1. A reproduction run from the shipped binary (`bench/run.py`) on the public datasets listed in `bench/README.md`.
2. The decision rule written down **before** the run (see `bench/DECISION.md` for the format and rules).
3. Dev split for tuning, held-out split for confirmation, a paired bootstrap interval (`bench/compare.py`) for any claim of improvement.
4. The cost next to the gain: latency per query, memory per 1,000 chunks, build time.

A change that does not help is still welcome as a result: add a row summarizing the outcome to `BENCHMARKS.md` (failed candidates stay recorded there and in `bench/DECISION.md`).

## Changes that touch security

Keep the model in the README true. New tools must be read-only over MCP; anything that writes needs an explicit CLI command. Add a test that fails without your change. See [SECURITY.md](SECURITY.md) for how to report a vulnerability.

## Merge requests

One topic per merge request, tracked by a GitLab issue, with the evidence in the description. Commits follow [Conventional Commits](https://www.conventionalcommits.org/): `type(scope): summary`, 72 characters at most (a merge request title, 60), with `type` one of `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`, `style` or `revert` (`scripts/check-commits.py` checks it). Those types decide the next version: [docs/VERSIONING.md](docs/VERSIONING.md). New to the code? Issues labelled [good first issue](https://gitlab.com/johanproust/footnote/-/labels?search=good+first+issue) are small and self-contained. Issue structure, Epic nesting, and AI attribution rules are documented in [docs/ISSUE-RULES.md](docs/ISSUE-RULES.md) and tracked with `python scripts/agent_metrics.py`; Rust code follows [docs/RUST-RULES.md](docs/RUST-RULES.md). AI agents filing issues, comments, or merge requests sign them with their agent name, model, and logo (see [docs/AGENT-SIGNATURES.md](docs/AGENT-SIGNATURES.md)).

## When a CI job does not run

A merge request pipeline runs `mr:commits`, plus `test:release-job` when `.gitlab-ci.yml` or
`scripts/test_github_release_job.py` changes. A red or waiting job does not always mean your change is wrong.

### Find the cause

Open the job page, or list the pipeline's jobs with their `failure_reason` and `queued_duration`:

```bash
glab api "projects/:id/pipelines/<pipeline-id>/jobs"
```

| What you see | What it means | What to do |
|---|---|---|
| `ci_quota_exceeded`: failed in 0 s, empty log | The hosted compute quota is used up. No script ran. | Check locally. Retry only after the quota is back or the job points at your own runner. |
| `stuck_pending_no_matching_runners` | No available runner has the job's tag. No script ran. | Check the runner variables below and that the runner is online. |
| `runner_interrupted` | The runner stopped the job before it finished. This says nothing about your change. | Retry that job once. The automatic retry in `.gitlab-ci.yml` does not list this reason. |
| `pending` for a long time, no `failure_reason` | The job is queued for a shared runner. It can wait over an hour for a script that takes seconds. | Wait, or check locally. |
| `script_failure`, with an error in the log | A real failure. | Fix it, then push. |

`installer:windows` is manual and allowed to fail in merge request pipelines, so a quota failure there does not fail the
pipeline. In a release tag pipeline it is not allowed to fail.

### Check locally

For `mr:commits`:

```bash
git fetch origin
python scripts/check-commits.py origin/main
python scripts/check-commits.py --mr-title "<merge request title>"
python scripts/next-version.py --check
```

For `test:release-job`. It needs `sh` and `jq`; without `FOOTNOTE_REQUIRE_JQ=1`, a missing tool skips the tests instead
of failing:

```bash
FOOTNOTE_REQUIRE_JQ=1 python scripts/test_github_release_job.py
```

The full repository gate, which CI does not run:

```bash
bash scripts/check.sh --full
```

A local pass does not change the job's status in GitLab. Put the commands and their output in the merge request
description.

### Use your own runner

In **Settings > CI/CD > Variables**, set `LINUX_RUNNER`, `WINDOWS_RUNNER` or both to your runner's tag. They replace the
hosted defaults, `saas-linux-small-amd64` and `saas-windows-medium-amd64`. Leave **Protect variable** off, or merge
request pipelines on unprotected branches will not see it.

- The Linux runner needs the Docker executor, because the jobs name their images. `docker:image` also needs privileged
  mode.
- The Windows jobs are written for Windows Server 2022: Windows PowerShell 5.1, the Visual Studio C++ Build Tools and
  CMake, and rights to install LLVM. `install-smoke:windows` also needs Docker.
- The variables apply to release pipelines too, so the runner would see the signing key and the other release secrets.
  Use a machine you trust with them, or delete the variables before a release.

After setting a variable, start a new merge request pipeline (the merge request's **Pipelines** tab, **Run pipeline**).
An existing job keeps the tag it was created with. Delete the variables to go back to the hosted runners.

### Avoid duplicate pipelines while the quota is used up

- To rerun a check, retry the job inside its merge request pipeline. **Build > Pipelines > Run pipeline** starts a
  separate web pipeline: it has no `mr:commits`, and its Linux install smoke tests start on their own.
- Each push to an open merge request starts another pipeline. Check locally first, then push once.
- Cancel the pending pipelines that a newer push has replaced.
- Do not retry a `ci_quota_exceeded` job until the quota is back or a runner variable is set. With a new variable, start a
  new pipeline instead.
- To release without hosted CI, follow [Local release](docs/VERSIONING.md#local-release-bypassing-gitlab-ci).
