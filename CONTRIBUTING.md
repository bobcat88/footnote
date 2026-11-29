# Contributing

Thanks for looking. Footnote is small on purpose, and every claim in it has a receipt, so the rules are about evidence.

## Run the checks

`bash scripts/check.sh` runs every check (formatting, clippy for each feature set, tests, launcher and site checks); the pre-push hook runs it, and GitLab CI does not repeat it ([ADR 0002](docs/adr/0002-local-checks-before-push.md), [ADR 0013](docs/adr/0013-gitlab-ci-and-releases.md)). Piece by piece:

```bash
cargo fmt --check
cargo clippy --all-targets
cargo test                        # passes on a fresh checkout; tests needing models, .venv or indexers skip and say why
python scripts/setup_tests.py     # prepares all of it: .venv, the test models, and reports the code indexers on PATH
```

All three must pass. Tests that need a model are in `tests/hybrid*.rs`; they use the models under `artifacts/models/`.

## Build and install a local release binary

Release builds include llama.cpp (`dist-workspace.toml`), which runs GGUF models such as `jina-v5-nano`. A local build
without it cannot load them: recall falls back to keywords and new memories get no vectors. Build the same way:

- **Prerequisites:** CMake and libclang (LLVM) on PATH, plus the C++ build tools (Visual Studio Build Tools on Windows).
- **Windows** (PowerShell): a short target folder keeps llama.cpp's build paths under the Windows limit (#506), and
  `MSBUILDDISABLENODEREUSE=1` stops MSBuild from leaving worker processes running after the build.

  ```powershell
  $env:MSBUILDDISABLENODEREUSE = "1"; $env:CARGO_TARGET_DIR = "C:\t\fn"
  cargo build --release --features llama
  footnote update --from C:\t\fn\release\footnote.exe
  ```

- **Linux and macOS:** `cargo build --release --features llama`, then `footnote update --from target/release/footnote`.

`footnote update --from` warns when the new binary has no llama.cpp while Memory uses a GGUF model, and `footnote models
use` refuses such a model on a build without it. After switching builds, `footnote rebuild-embeddings` gives every
memory its vector.

### Optional: embed documents on the GPU (Windows, Vulkan)

The installer's engine is a `--features gpu-module` build (implies `llama`): ggml's backends are modules loaded at run time,
with `llama.dll`, `ggml.dll`, `ggml-base.dll` and the `ggml-cpu-*.dll` modules beside `footnote.exe`. The Vulkan module,
`ggml-vulkan.dll` (about 43 MB, its compiled shaders inside), is a separate release asset with its own `.sha256`; the engine uses it once it sits in
`<state dir>\gpu\ggml-vulkan.dll` (#677). Without it, or in a build without `gpu-module` (dist's archives, dev builds),
documents embed on the CPU (`#657`; see `BENCHMARKS.md`).

- **What uses it:** only bulk document embedding, that is the docs embedding worker and `footnote rebuild-embeddings`. Queries,
  the daemon and every other command stay on the CPU and never start Vulkan. The discrete GPU with the most free memory is used
  (never an integrated one, never one with less than 1 GiB free). Vectors of the two devices agree to a cosine of 0.999 or more,
  so one index may hold both.
- **Fallback:** no Vulkan loader, no driver, no usable GPU, a failed model load or a failed decode all put embedding back on the
  CPU, with one line on stderr and the reason in `footnote models list` (`embedding_device`) and `footnote status`
  (`embedding_device.last_run`). `FOOTNOTE_EMBED_DEVICE=cpu` forces the CPU.
- **Build:** `--features vulkan` (implies `gpu-module`) builds the engine and the Vulkan module from one ggml, as the installer
  job does (`installer:windows` in `.gitlab-ci.yml`). It needs the Vulkan SDK (`glslc`, headers, `vulkan-1.lib`; set `VULKAN_SDK`) on top of the prerequisites above, and a short
  target folder. The first build may fail with `not a CMake build directory (missing CMakeCache.txt)`, a race between steps
  of llama.cpp's shader generator under MSBuild; run it again (up to three times).

  ```powershell
  $env:VULKAN_SDK = "C:\VulkanSDK\1.4.363.0"; $env:CARGO_TARGET_DIR = "C:\t\fn"
  cargo build --release --features vulkan
  ```

- **Where the files are:** llama-cpp-sys-2 leaves them in its build folder, `target/release/build/llama-cpp-sys-2/<hash>/out/`:
  `bin/` holds `llama.dll`, `ggml.dll` and `ggml-base.dll`, `backends/` the modules. Copy them beside `footnote.exe` and
  `ggml-vulkan.dll` into `<state dir>\gpu\` to run it.
- **Check:** with `FOOTNOTE_GPU_TEST_MODEL` set to a jina-v5-nano folder and `ggml-vulkan.dll` in `target/test-state/gpu/`,
  `cargo test -p footnote-search --features vulkan --test gpu_embedding` compares GPU and CPU vectors (it passes without a GPU).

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
