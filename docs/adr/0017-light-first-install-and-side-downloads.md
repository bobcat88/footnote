# ADR 0017: Light first install and heavy components as side downloads

Accepted 15 December 2026. Issue #387.

## Context

Footnote's Windows installer (`installer/footnote.iss`) and cross-platform release archives (`dist-workspace.toml`) ship a single-user local installation (`%LOCALAPPDATA%\Programs\footnote` on Windows). Before `#458`, the installed Windows directory (`0.16.0`) totaled **81.58 MiB (85,544,228 B)** because it bundled `llama.cpp` shared libraries and all nine `ggml-cpu-*.dll` backends alongside `footnote.exe`, `footnote-launcher.exe`, VC++ CRT DLLs, and the Inno Setup uninstaller.

Two foundational pieces are now merged on `main`:
- **`#388` (`src/plugins.rs`, launcher Plugins view):** signed, SHA-256-verified, consent-gated optional plugin manager downloading to `<state>/plugins/<name>/`.
- **`#458` (`crates/gguf-runtime`):** moved `llama.cpp` and CPU backends out of `footnote.exe` into the optional `gguf-runtime` plugin, cutting **21,774,336 B (−25.4%)** from installer-copied files (`19.14 MB` → `16.28 MB` compressed setup `.exe`).
- **`#674` / `#677`:** moved `ggml-vulkan` GPU support into a separate side download (`<state>/gpu/ggml-vulkan.dll`).

This ADR records the **post-`#458` (`0.18.0`)** measured footprint on Windows, documents the built-in vs. side-download decision for every component `>= ~1 MB`, sets the first-install size target, and lists the follow-up issues.

## Measured footprint (`0.18.0`, 15 December 2026)

### Windows installed bundle (`%LOCALAPPDATA%\Programs\footnote`)

Measured with `Get-ChildItem -File` (excluding `.replaced-*` upgrade backups), `dumpbin /SUMMARY`, `dumpbin /DEPENDENTS`, and `cargo bloat --release --locked --features gpu-module --crates` (built into `D:\t\fn-387\release`). `footnote.exe --version` reports `0.18.0` (SHA-256 `9C81F65FF428D772DF0D9D75C0F55535078BA9E973BBA2FE45F2237E7F60F092`).

| Component | Platform status | Size (Bytes) | Size (MiB) | Source |
|---|---|---:|---:|---|
| `footnote.exe` (`0.18.0`) | Windows measured | 52,539,392 | 50.11 | Installed binary |
| `footnote-launcher.exe` (`0.18.0`) | Windows measured | 6,657,536 | 6.35 | Installed binary |
| VC++ CRT (`vcruntime140*`, `msvcp140*`, `vcomp140`) | Windows measured | 961,168 | 0.92 | App-local DLLs |
| `unins000.exe` + `unins000.dat` | Windows measured | 5,137,982 | 4.90 | Inno Setup uninstaller |
| `INSTALLER-README.md` | Windows measured | 3,158 | 0.00 | Installed doc |
| **First-install total (`0.18.0`)** | **Windows measured** | **65,299,236** | **62.27** | **10 active files** |
| Copied files (without generated `unins000.*`) | Windows measured | 60,161,254 | 57.37 | 8 files |
| `plugins/gguf-runtime/` (Alder Lake host) | Windows measured (side) | 4,890,208 | 4.66 | `<state>/plugins/gguf-runtime/` |
| `gpu/ggml-vulkan.dll` | Windows measured (side) | 45,196,288 | 43.10 | `<state>/gpu/ggml-vulkan.dll` |

### `footnote.exe` internal breakdown (`0.18.0`)

`dumpbin /SUMMARY` on installed `footnote.exe`: `.text` **30.51 MiB** (`31,989,760 B`), `.rdata` **17.41 MiB** (`18,251,776 B`), `.pdata` **1.33 MiB** (`1,392,640 B`), `.reloc` **464 KiB** (`475,136 B`), `.data` **460 KiB** (`471,040 B`).

`cargo bloat --release --locked --features gpu-module --crates` on `D:\t\fn-387\release\footnote.exe` (`52,654,080 B`, `.text` `30.6 MiB`):

| Sub-component inside `footnote.exe` | Measured `.text` / pre-link size | Notes |
|---|---:|---|
| Unattributed C/C++ static libs (`.text` + `.rdata`) | ~18.5 MiB `.text` + bulk of 17.4 MiB `.rdata` | Dominated by `ort-sys` (`onnxruntime.lib` `359.95 MB` pre-link; delay-loads `d3d12.dll`, `directml.dll`, `dxgi.dll`) |
| `footnote` (CLI, MCP, hooks, daemon, app) | 3.3 MiB `.text` | Core Rust executable |
| `footnote_code` + `tree-sitter` (7 grammars) | 1.6 MiB `.text` (`footnote_code`) + 48.5 KiB (`tree_sitter`) | Pre-link `.rlib`s for `tree-sitter` + 7 C grammars total `11.35 MiB` (mostly `.rdata` parse tables) |
| `tantivy` + `bitpacking` + `tantivy_columnar` + `tantivy_sstable` | 1.69 MiB `.text` | Core lexical search (`121.8 MB` `libtantivy.rlib` pre-link) |
| `std` | 1.4 MiB `.text` | Rust standard library |
| `html_to_markdown_rs` | 955.3 KiB `.text` | Docs crawler HTML-to-Markdown |
| `footnote_search` / `footnote_library` / `footnote_memory` / `footnote_core` | 1.95 MiB `.text` combined | `652.4 + 626.9 + 461.7 + 258.7 KiB` |
| `tokenizers` + `fancy_regex` + `regex_*` + `aho_corasick` | ~1.21 MiB `.text` | Tokenizer & regex engines |
| `rustls` + `webpki` + `ring` + `ureq` | ~645 KiB `.text` | HTTPS download & bundle signature verification |
| `pdfium_render` | 218.4 KiB `.text` | Thin dynamic FFI wrapper (`pdfium.dll` is NOT bundled) |
| `rusqlite` + `libsqlite3_sys` | 112.9 KiB Rust `.text` + `sqlite3.lib` (`8.13 MB` pre-link) | Core SQLite storage (`sqlcipher` off in default release) |

### Cross-platform comparison (Linux & macOS)

| Platform | Binary / Bundle | Status | Size | Notes |
|---|---|---|---:|---|
| Windows `x86_64` | Installed dir (`0.18.0`) | **Measured** | **62.27 MiB** (`50.11 MiB` `footnote.exe`) | `6.35 MiB` launcher, `0.92 MiB` VC++ CRT, `4.90 MiB` uninstaller |
| Linux `x86_64` | `footnote` ELF (`0.17.0` post-`#458`, `dist`) | **Measured** (`docs/INSTALLER-COMPONENT-SIZES.md`) | **51.54 MiB** (`12.59 MiB` `xz -6`) | No launcher/uninstaller bundled in CLI archive; `gguf-runtime` side download `6.09–6.74 MiB` |
| macOS `arm64`/`x86_64` | `footnote` Mach-O | **Estimated** | **~50–55 MiB** (`footnote` binary) | Not yet built in `dist-workspace.toml`; expected near Linux ELF without static `libstdc++` |

## Component decisions (`>= ~1 MB`)

| Component | Footprint impact | Decision | Rationale |
|---|---|---|---|
| `gguf-runtime` (`llama.cpp` + CPU backends) | −21.77 MB copied files (`#458`); `4.66 MiB` side download on Win (`6.09–6.74 MiB` Linux) | **Side download (Done, `#458`)** | Only needed when user selects a GGUF embedding model; signed `#388` plugin |
| Vulkan GPU module (`ggml-vulkan.dll`) | `43.10 MiB` on Windows (`45,196,288 B`) | **Side download (Done, `#674`/`#677`)** | Large GPU shader/SDK payload; downloaded on demand to `<state>/gpu/` |
| ONNX Runtime (`ort` / `onnxruntime.lib`) | Largest single contributor in `footnote.exe` (~20–25 MiB est. post-LTO/strip; `359.95 MB` `.lib` pre-link) | **Built-in now; future side-download candidate** | Keeps default ONNX models (`bekko-a8m`, `gte-small`) working offline out of the box. Moving to `ort` `load-dynamic` (`onnxruntime.dll`/`.so`) via `#388` is the next biggest size win (~−20 to −25 MiB) |
| Tree-sitter grammars | `11.35 MiB` `.rlib` pre-link for 7 core languages (`TS`, `Rust`, `C`, `Python`, `Java`, `JS`, `Go`); COBOL/JCL are pure Rust | **Core 7 built-in; heavy/niche grammars as side downloads** | Core 7 cover everyday repos with bounded parse tables; heavy grammars like C++ (`#386`) and any future large grammars must use `#388` plugins |
| PDFium + OCR (`pdfium.dll`, `pypdfium2`, `rapidocr-onnxruntime`) | `pdfium-render` FFI wrapper is `218.4 KiB` `.text` (`+425 KiB` stripped delta, ADR 0004); `pdfium.dll` is `7.47 MiB`; Python OCR `.venv` is `>100 MiB` | **Side download / external helper (Keep out of installer)** | `pdfium.dll` is already excluded from `installer/footnote.iss` and loaded from `.venv` or `<state>/modules/pdfium/`. Pure-Rust Office extractors stay built-in (`+556 KiB`) |
| SQLite (`rusqlite` / `libsqlite3-sys`, optional SQLCipher) | `8.13 MB` `sqlite3.lib` pre-link (~1–2 MiB post-link) | **Built-in** | Core authority store (`sources`, `chunks`, `records`, `memories`); cannot be optional |
| Tantivy (`tantivy` + `bitpacking` + columnar) | `1.69 MiB` `.text` | **Built-in** | Core lexical search engine; cannot be optional |
| Core Rust runtime, CLI/MCP/Hooks, `footnote-launcher.exe`, VC++ CRT | `~10–12 MiB` `.text` in `footnote.exe` + `6.35 MiB` launcher + `0.92 MiB` CRT | **Built-in** | Essential entry points and clean-Windows runtime dependencies |

## First-install size trajectory

- **Pre-`#458` (`0.16.0`):** `81.58 MiB` (`85,544,228 B`) installed directory on Windows (`18.25 MiB` setup `.exe`).
- **Current (`0.18.0`, post-`#458`):** `62.27 MiB` (`65,299,236 B`) installed directory on Windows (**−19.31 MiB / −23.7%**; `15.53 MiB` setup `.exe` measured at `0.17.0`).
- **Near-term target (keep ORT built-in; C++ `#386` and PDFium as `#388` plugins):** `<= 62 MiB` installed (zero regression when adding heavy languages or in-process PDFium).
- **Long-term target (if `ort` moves to `load-dynamic` side download):** **~37–42 MiB** installed on Windows (`footnote.exe` ~25–30 MiB), a **~50% reduction** from the pre-`#458` baseline.

## Follow-up issues

1. **Already open / done:**
   - `#388`: Signed plugin manager and launcher Plugins screen (**done**).
   - `#458`: Optional `gguf-runtime` plugin (**done**).
   - `#674` / `#677`: Optional `ggml-vulkan` GPU side download (**done**).
   - `#386`: Optional C++ tree-sitter grammar (**existing**).
2. **To file (one per component moved out):**
   - **ONNX Runtime (`ort`) dynamic plugin:** evaluate `ort` `load-dynamic` + signed `onnxruntime` `#388` plugin (target: ~−20–25 MiB from `footnote` binary while preserving offline fallback or prompt-on-first-embed UX).
   - **Optional `pdfium` `#388` plugin:** ship signed `pdfium.dll` / `libpdfium.so` / `libpdfium.dylib` (`7.47 MiB` Win) as an on-demand plugin so users without a Python `.venv` can enable fast in-process digital PDF extraction (ADR 0004 Option B2).
   - **Per-grammar tree-sitter plugin split (post-`#386`):** evaluate splitting `tree-sitter-typescript` (`3.55 MiB` pre-link `.rlib`) and other heavy grammars into `#388` plugins once `#386` establishes the dynamic grammar plugin ABI.
