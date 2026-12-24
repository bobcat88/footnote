# Embedding Model Matrix & Setup Playbook

Guide to choosing and configuring local embedding models in Footnote by **licence**, **hardware**, and **corpus language**. Every measurement comes directly from [`BENCHMARKS.md`](../BENCHMARKS.md) and [`src/models.rs`](../src/models.rs).

You can also inspect recommendations for the current machine from the CLI:

```bash
footnote models recommend                                # inspect CPU, RAM, GPU, and full matrix
footnote models recommend --language fr                  # target French / bilingual workloads
footnote models recommend --language fr --commercial     # restrict to MIT / Apache-2.0 models
```

---

## 1. Quick Selection Matrix (`Licence × Hardware × Language`)

| Licence | Hardware tier | Language | Recommended stack | Latency / footprint | Setup command |
|---|---|---|---|---|---|
| **Commercial OK** (`MIT`) | Standard CPU (`≥ 8 GiB` RAM, AVX2) | English, French, or Mixed | **`bekko-a8m` + `gte-small`** *(shipped default)* | `199.2 MB` disk · Search p95 `42 ms` · about `280 MB` warm daemon (Windows, `INF-35`) | `footnote models install bekko-a8m gte-small && footnote models use bekko-a8m gte-small` |
| **Commercial OK** (`MIT`) | Low-RAM / Managed Laptop (`< 8 GiB` RAM or no resident daemon) | English, French, or Mixed | Default pair with `memory.resident = false` (or **lexical-only** with `footnote_subword_v2`) | No resident daemon (`0 MB` model RAM if lexical-only, `3.79 ms` p50) | `footnote config set memory.resident false` |
| **Non-commercial only** (`CC-BY-NC-4.0`) | Standard CPU (release build + optional GGUF runtime) | French or Mixed EN/FR | **`jina-v5-nano`** (`Q8_0` GGUF) | `232.9 MB` disk · Search p95 `69 ms` · **+0.103** FR / **+0.083** mix nDCG@10 | `footnote models install jina-v5-nano --yes && footnote models use jina-v5-nano` |
| **Non-commercial only** (`CC-BY-NC-4.0`) | CPU or Discrete Vulkan GPU (bulk Library indexing) | French or Mixed EN/FR | `jina-v5-nano` + Vulkan GPU | `83.8–85.0 chunks/s` bulk index (`166 MiB` VRAM); queries stay on CPU | `footnote gpu enable` |
| **Check model card** (GGUF header) | Standard CPU or Vulkan GPU (optional GGUF runtime) | Custom / BYO | Your own embedding `.gguf` (`footnote models import`) | Depends on imported model; auto-detects `jina-v5`, `e5`, `embeddinggemma`, and `qwen3` prefixes | `footnote models import <file.gguf>` |
| **Commercial OK** (`MIT` / `Apache-2.0`) | Air-gapped / Offline Enterprise | Any | Pre-staged `bekko-a8m` + `gte-small` + `library.crawler_enabled = false` | Zero outbound network calls at runtime | Copy `<state>/models/` + `footnote config set library.crawler_enabled false` |

> **Licence boundary:** Default models (`bekko-a8m`, `gte-small`) and legacy ONNX options (`e5-small`, `minilm`) are `MIT` or `Apache-2.0` and safe for commercial deployment. `jina-v5-nano` and `jina-v5-small` are **`CC-BY-NC-4.0` (no commercial use)**; third-party imported GGUFs carry whatever licence is recorded in their GGUF header (shown by `footnote models list` and `footnote models import`).

---

## 2. Measured Model Scorecard & BYO GGUF Support

### Catalog & Evaluated Candidates

| Model | Licence | Runtime | Download size | Mixed (`nDCG@10`) | English SciFact (`nDCG@10`) | French (`Alloprof` / `Syntec`) | Speed | Status |
|---|---|---|---|---|---|---|---|---|
| **`bekko-a8m` + `gte-small`** | `MIT` | IN-PROCESS ONNX (`int8`) | `164.5 MB` + `34.7 MB` | **0.489** (ref) | **0.747** (ref) | **0.473** (`0.4824` heldout-updated `subword_v2`) / **0.795** | Search p95 **42 ms**, encode p95 **17 ms** | **Shipped default** |
| **`jina-v5-nano`** | `CC-BY-NC-4.0` *(NC)* | `llama.cpp` (`Q8_0` GGUF) | `232.9 MB` | **0.572** (`+0.083`) | — | **0.578** (`+0.103`) | Search p95 **69 ms** | **Opt-in French / mixed** |
| `jina-v5-small` | `CC-BY-NC-4.0` *(NC)* | `llama.cpp` (`Q8_0` GGUF) | `~639.0 MB` | **0.579** (`+0.080`) | — | **0.589** (`+0.100`) | Encode p95 **98 ms** | Evaluated; not adopted ([ADR 0008](adr/0008-docs-embedding-model.md)) |
| `embeddinggemma-300m` | Gemma Terms | `llama.cpp` (`Q8_0` GGUF) | `~334.0 MB` | **0.560** (`+0.061`) | **0.786** (`+0.040`) | — | Encode p95 **61 ms** | Evaluated; not adopted ([ADR 0008](adr/0008-docs-embedding-model.md)) |
| `e5-small` | `MIT` | IN-PROCESS ONNX (`int8`) | `135.4 MB` | Below default pair | Below default pair | Below default pair | — | Evaluated (`BENCHMARKS.md`) |
| `minilm` | `Apache-2.0` | IN-PROCESS ONNX (`int8`) | `135.4 MB` | Below default pair | Below default pair | Below default pair | — | Evaluated (`BENCHMARKS.md`) |

### Auto-Detected Imported GGUF Families (`footnote models import`)

Release builds (or builds with `--features llama`), with the optional GGUF runtime installed (`footnote plugins install gguf-runtime --yes`, about 5 MB on Windows and 7 MB on Linux: llama.cpp and the one CPU module for the processor, signed and checked before each load, #458), can import any GGUF embedding model offline via `footnote models import <file.gguf>`. `footnote models install` of a GGUF model offers the runtime, with its version and size, and downloads nothing without `--yes`; declining or removing it leaves the default ONNX models working. Footnote reads GGUF metadata, verifies it is an embedding architecture (rejecting chat models and rerankers), copies it into `<state>/models/<name>/`, writes `manifest.json`, and attaches known query/passage prefixes automatically (`src/models.rs`):

| Family token match | Auto-configured prefixes |
|---|---|
| `jina-v5` | `query_prefix: "Query: "`, `passage_prefix: "Document: "` |
| `e5` | `query_prefix: "query: "`, `passage_prefix: "passage: "` |
| `embeddinggemma` | `query_prefix: "task: search result \| query: "`, `passage_prefix: "title: none \| text: "` |
| `qwen3` + `embedding` | Instruct query prefix (`Instruct: Given a web search query...`) |

### What Was Tested & Rejected

- **French Snowball dual-stemming ([ADR 0005](adr/0005-bilingual-lexical-stemming.md)):** Rejected because it inflated Tantivy disk footprint by `+24%–105%`, slowed builds by `+84%–164%`, and regressed English SciFact hybrid precision (`-0.0060`). Instead, Footnote ships **`footnote_subword_v2`** (13 French elision prefixes stripped + English stemmer), lifting `Alloprof FR` (`+0.0181` lexical / `+0.0083` hybrid) while keeping English and code identifiers bit-exact.
- **CPU INT8 Cross-Encoder Rerankers ([ADR 0006](adr/0006-cross-encoder-reranker.md)):** Rejected for default search because sub-25 ms candidates hurt French and English precision and multilingual rerankers cost `134–259 ms` p50/p95 (`+0.0092` on Alloprof) vs already-shipped `jina-v5-nano` (`+0.103` at `69 ms` total search p95).
- **Larger docs-only GGUF embedding models ([ADR 0008](adr/0008-docs-embedding-model.md)):** Evaluated `jina-v5-nano`, `embeddinggemma-300m`, `qwen3-embedding-0.6b`, `harrier-oss-v1-0.6b`, and `jina-v5-small` across `145` queries (`60` blind unseen held-out + `85` established docs). `0/5` candidates cleared all unseen quality, bootstrap CI, and CPU latency/RAM gates over the shipped `bekko-a8m` + `gte-small` pair (`embeddinggemma-300m` overfit established docs and regressed `ruff`; `0.6B` models inflated RSS to `~833 MiB` and ran `3–5×` slower on CPU).

---

## 3. Hardware & Runtime Profiles

### Low-RAM / Managed Laptops (`memory.resident = false` or Lexical-Only)

- Setting `memory.resident = false` keeps no resident daemon. With the default models on Windows, that daemon holds about `280 MB` warm and `45 MB` after unloading (`INF-35`). An MCP server that recalls by meaning then loads its own copy (about `280 MB`). The setting respects strict corporate `policy.json` locks (`{"options": {"memory.resident": {"value": false, "reason": "..."}}}`).
- Adjusting `memory.idle_seconds` (`60`–`86400`, default `1800`) unloads idle encoders sooner.
- Without downloaded models, Tantivy lexical retrieval (`footnote_subword_v2` + BM25) still provides `3.79 ms` p50 recall (`0.750 any@5` on `MEM-31`) with zero model RAM.

### Standard Multi-Core CPU (Default)

- Uses statically linked ONNX Runtime (`int8`) plus runtime-dispatched **AVX2** `dot_i8` (`2.78×–3.33×` faster dense vector scans, `2.10 ms` at 50k × 384d, `INF-26`) and parallel `Dense::scan` above `65,536` vectors (`2.23×–2.61×` at 250k vectors, `INF-30`).
- Tune background Library CPU usage without affecting interactive queries:
  ```bash
  footnote config set library.embed_effort low      # 1-2 threads
  footnote config set library.embed_effort medium   # half of physical cores (default)
  footnote config set library.embed_effort high     # all physical cores minus 1 P-core
  ```

### Discrete GPU (Vulkan Bulk Indexing Only)

- Interactive **single-query search always stays on CPU** (DirectML single queries on an AMD Radeon RX 6800 were `10×–34×` slower than CPU).
- For **bulk Library GGUF embedding**, opt in to the SHA-256-verified Vulkan add-on (`ggml-vulkan.dll`, ~42 MB download, `seqs = 1` per `INF-31`, `83.8–85.0 chunks/s` at `166 MiB` VRAM on `jina-v5-nano`):
  ```bash
  footnote gpu enable    # downloads & SHA-256 verifies ggml-vulkan.dll
  footnote gpu disable   # removes GPU add-on and reverts to CPU
  ```

### Air-Gapped & Enterprise Policy

- Pre-stage the `<state>/models/` directory (matching `manifest.json` + SHA-256 hashes from a connected build, or import local `.gguf` files offline with `footnote models import`).
- Lock down network access and storage path via CLI or company `policy.json`:
  ```bash
  footnote config set library.crawler_enabled false
  footnote config set library.corpora_dir /path/to/managed/corpora
  ```

---

## 4. Setup Playbook

### Playbook A — Default Commercial Setup (Recommended Start)

```bash
footnote models install bekko-a8m gte-small
footnote models use bekko-a8m gte-small
footnote install
```

### Playbook B — Personal French / Bilingual Precision Upgrade (Optional Vulkan GPU)

```bash
footnote models install bekko-a8m gte-small jina-v5-nano
footnote models use jina-v5-nano                 # CC-BY-NC-4.0: personal / non-commercial only
footnote gpu enable                              # optional: discrete Vulkan GPU for bulk Library embedding
```

### Playbook C — Low-RAM / Short Idle / Lexical Fallback

```bash
footnote config set memory.idle_seconds 300      # unload encoder after 5 min idle
# OR keep no resident daemon:
footnote config set memory.resident false
```

### Playbook D — Switching Models Without Re-Embedding Everything

Footnote keeps a global content-addressed SQLite cache (`<state>/embed-cache.db`, keyed by `(model_sha256, content_key)`, `INF-32`), so matching chunks in upgraded doc sites or worktrees reuse cached vectors (`26.5k chunks/s`, excluding `personal` and encrypted DBs):

```bash
footnote models use <new-model>                  # updates Memory active model; existing DBs keep working
footnote --db path/to/corpus.db rebuild-embeddings --model ~/.footnote/models/<new-model>
```
