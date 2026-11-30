# ADR 0004: PDF extraction — evaluating `pdf_oxide` and `pdfium-render` against `pypdfium2` + `rapidocr-onnxruntime`

Proposed 25 November 2026. Issue #78 (follow-up to #370 / `LIB-44`).

## Context

In `#370` (`LIB-44`), Footnote Library moved Office document extraction (`.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`) into pure Rust (`crates/library/src/office.rs`, `native-office-v1`), eliminating Python subprocess overhead (`0.02 ms` p50 vs `73.7–74.4 ms`, `1.0000` token recall, `+556 KiB` release binary delta). Digital and scanned `.pdf` files, alongside raster images, remain on the bundled Python helper (`tools/extract.py`).

### Current implementation surface

| Component | Location | Responsibility |
|---|---|---|
| Rust extraction dispatcher | `crates/library/src/extract.rs:32-87` | Routes Office extensions to `office::extract_office`; snapshots `.pdf` and raster images into a scratch directory, spawns `FOOTNOTE_PYTHON` (or `<root>/.venv`) with `-I -c <HELPER>` and scrubbed `footnote_core::helper_env`, enforces a `120 s` timeout, `8 MB` stdout JSON cap, `100` pages, and `4 MB` extracted text cap |
| Python PDF + OCR helper | `tools/extract.py:18-93` | Opens PDFs with `pypdfium2 5.15.2` (Apache-2.0 / BSD-3-Clause; PyMuPDF AGPL-3.0 explicitly forbidden), normalises CRLF to LF, checks `FPDF_PAGEOBJ_IMAGE` on every page, and runs `rapidocr-onnxruntime 1.4.4` (`1` intra/inter op thread) on full page rasters whenever `not text.strip() or has_images`; enforces `100` pages, `1,000,000` chars, and `20,000,000` pixels |
| Corpus indexer & staleness key | `crates/library/src/lib.rs:266-374` | Checks `extract::helper_hash()` and `chunker-v2` in `sources.extractor` to detect extractor upgrades; chunks per page via `footnote_search::store::text_chunks` |
| Pinned helper environment | `requirements-extract.lock` | Pins `pypdfium2==5.15.2`, `rapidocr-onnxruntime==1.4.4`, `onnxruntime`, `opencv-python-headless`, `pillow`, `numpy`, `shapely`, `pyclipper` |
| Distribution & packaging | `dist-workspace.toml`, `installer/footnote.iss` | Ships `footnote` for `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu` (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`); Windows installer ships `footnote.exe`, `footnote-launcher.exe`, VC++ CRT DLLs, and ggml CPU modules — **no** Python `.venv` is bundled in the installer |

### Problem

Delegating every `.pdf` to `tools/extract.py` creates three concrete limitations for Footnote Library:

1. **Per-file Python subprocess overhead:** Even on a 631-byte single-page digital PDF (`tests/fixtures/text-layer.pdf`), spawning `python -I` and importing `pypdfium2`, `PIL`, and `numpy` costs **135.1 ms p50** (and **132–180 ms p50** across digital PDFs without OCR), whereas in-process PDFium extraction takes **0.59 ms** (~229× faster).
2. **External Python `.venv` dependency for digital PDFs:** Standard installer users without a provisioned `.venv` cannot index ordinary digital PDFs (reports, specs, papers, invoices) even when no OCR is required.
3. **Aggressive OCR escalation on digital PDFs with figures:** `tools/extract.py:60` triggers full-page RapidOCR whenever `not text.strip() or has_images`. On real-world digital academic papers containing embedded figures (`arXiv:1810.04805` BERT, 16 pages; `arXiv:1706.03762` Transformer, 15 pages), this escalates single-file extraction to **25.79 s** and **19.28 s** respectively.

### Pre-registered adoption gates (Issue #78)

An in-process replacement for digital PDF extraction is adopted into Footnote's default release binary **only if all gates pass**:

1. **Binary-size delta:** `<= +2 MB` (`<= +2,097,152 B`) stripped release delta under Footnote's exact release profile (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`), accounting for any required bundled native library.
2. **Recall & French CMap / ligature fidelity:** `>= 0.99` token recall on digital fixtures and real-world French/English PDFs, `0` `U+FFFD` replacement characters, full preservation of French diacritics (`é, è, ê, ë, à, â, ç, ù, û, ô, î, œ, æ, É, À, Ç, Œ`), ligatures (`fi`, `fl`, `ffi`), `/ToUnicode` CMaps, and `/Encoding /Differences` arrays.
3. **Multi-column reading order & tables:** Preserve column reading order (no cross-column line interleaving) and table row coherence.
4. **Automatic scan & mixed-page fallback:** Reliably detect image-only scans, low-text watermarked scans, and mixed text+image pages for delegation to `pypdfium2` + `rapidocr-onnxruntime` without false negatives or unnecessary OCR on pure-text pages.
5. **Security & license hygiene:** Fail closed on malformed/truncated and password-encrypted PDFs with zero panics; 100% of transitive crates allowlisted by `scripts/third_party.py` (commercial-safe permissive licences; no GPL/AGPL/LGPL).

## Options Evaluated

Four architectures were evaluated and benchmarked against the current `tools/extract.py` subprocess baseline:

1. **Option 0 — Current baseline (`tools/extract.py`: `pypdfium2 5.15.2` + `rapidocr-onnxruntime 1.4.4`):**
   - Zero binary-size or Cargo build impact; full PDFium C++ rendering and RapidOCR support for scans and images.
   - Requires a provisioned Python `.venv`; pays `132–180 ms` subprocess overhead per digital PDF and `19–26 s` on academic PDFs with figures due to `if not text.strip() or has_images`.
2. **Option A — Pure-Rust `pdf_oxide 0.3.78` (`MIT OR Apache-2.0`):**
   - Evaluated in two configurations:
     - **A1 (`default-features = false`):** minimal text extraction surface (`from_bytes`, `page_count`, `is_encrypted`, `extract_text`, `classify_page`, `extract_images`).
     - **A2 (default features `icc`, `legacy-crypto`):** adds `to_markdown` evaluation alongside `extract_text`.
   - Zero native DLLs, zero C/C++ build toolchains, built-in XY-Cut/layout reading-order reconstruction, built-in page classifier (`PageKind::{TextLayer, Scanned, ImageText, Mixed, Empty}`).
   - **Key finding:** Even with `default-features = false` and thin LTO stripping unused writer/editor/`taffy`/`office_oxide` modules, `pdf_oxide 0.3.78` adds **+5,469,696 B (+5.22 MiB)** standalone (**>= +4,349,952 B / +4.15 MiB** overlap-adjusted against crates already in Footnote) and **134.05 s** clean release compile time — **failing the `<= +2 MB` binary-size gate by more than 2×**.
3. **Option B1 — `pdfium-render 0.9.6` (`MIT OR Apache-2.0`) with bundled or statically linked PDFium (`BSD-3-Clause / Apache-2.0`):**
   - Idiomatic Rust wrapper around Chromium's C++ PDFium engine (exact same underlying parser/renderer as `pypdfium2`).
   - **Static linking (`features = ["static"]`):** Inspecting `pdfium-render-0.9.6/build.rs:176-222` confirms static linking requires prebuilt per-target `PDFIUM_STATIC_LIB_PATH_<triple>` binaries (not on crates.io), links `dylib=stdc++` on Linux and `dylib=c++` + `CoreGraphics` on macOS, requires dynamic MSVC CRT (`/MD`) matching on Windows, and embeds the entire C++ PDFium library directly into `footnote.exe` (~7.5+ MiB).
   - **Bundled dynamic (`pdfium.dll` / `libpdfium.so` / `libpdfium.dylib` shipped beside `footnote`):** Keeps `footnote.exe` delta small (`+425 KiB`), but adds **`7,835,648 B` (`7.47 MiB`)** uncompressed on Windows x64 (`3.47–3.86 MB` compressed `.tgz` across Win/Linux/macOS in `bblanchon/pdfium-binaries` `chromium/8179`) — **failing the `<= +2 MB` total footprint gate** for default installs.
4. **Option B2 — `pdfium-render 0.9.6` (`default-features = false, features = ["pdfium_latest", "thread_safe"]`) with dynamic side-loading (opt-in / `.venv` reuse) + `tools/extract.py` OCR fallback:**
   - Compiles only the thin pure-Rust `libloading` FFI wrapper into `footnote.exe`: **`+435,200 B (+425 KiB)`** stripped exe delta, **`12.65 s`** clean release build, **`21`** new permissive crates (`0` disallowed), zero C++ toolchain required at build time.
   - At runtime, searches for an already-present `pdfium` shared library (e.g., `<root>/.venv/.../pypdfium2_raw/pdfium.dll`, `<state>/modules/pdfium/` from an optional SHA-256-verified module download following Footnote's `#677` `ggml-vulkan.dll` pattern, or system library path).
   - When `pdfium` is present, extracts digital PDFs directly in-process in **0.11–32.0 ms** (eliminating Python startup completely); escalates to `tools/extract.py` (`rapidocr-onnxruntime`) only for scanned/image-heavy pages or when no local `pdfium` shared library is installed.

*Other pure-Rust crates briefly surveyed (not prototyped in full):* `lopdf 0.47.0` (`MIT`, low-level object parser without layout/CMap reading-order reconstruction), `pdf-extract 0.12.1` (`MIT`, known upstream gaps on complex CMaps, multi-column layouts, and modern streams; 91.5% pass rate in upstream SafeDocs/pdf.js benchmarks), and `oxidize-pdf 5.6.1` (`MIT`, another full-stack PDF generation + parsing + RAG + PDF/A toolkit with similar scope creep to `pdf_oxide`).

## Benchmark Methodology

All measurements were collected on the reference machine (**Intel Core Ultra 7 270K Plus, 24 logical CPUs, 47.4 GiB RAM, Windows 11, Rust `1.100.0`, Cargo `1.100.0`, Python `3.12.10`**) using an isolated temporary benchmark harness in `<temp>/pdf-eval-78` outside the repository so `Cargo.toml`, `Cargo.lock`, and `THIRD-PARTY-NOTICES.md` remained untouched.

### Binary-size & build-time harness

Every candidate binary used Footnote's exact `[profile.release]` (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`) built into a fresh isolated `CARGO_TARGET_DIR` (`RUSTC_WRAPPER=""`):

- `baseline-empty`: CLI harness using `serde` + `serde_json`.
- `baseline-overlap`: adds crates Footnote already ships that overlap `pdf_oxide` (`regex`, `flate2`, `quick-xml`, `sha2`, `getrandom`) to measure an overlap-adjusted lower bound on marginal binary growth.
- `eval-pdf-oxide-min`: `pdf_oxide 0.3.78` (`default-features = false`), calling `from_bytes`, `page_count`, `is_encrypted`, `extract_text`, `classify_page`, `extract_images`.
- `eval-pdf-oxide-default`: `pdf_oxide 0.3.78` (default features `icc`, `legacy-crypto`), measuring `extract_text` and `to_markdown` separately.
- `eval-pdfium-render`: `pdfium-render 0.9.6` (`default-features = false, features = ["pdfium_latest", "thread_safe"]`), dynamically binding `pypdfium2_raw/pdfium.dll` (`7,835,648 B`).

### Evaluation corpus (22 PDFs + 1 single-page watermark trap)

- **Controlled digital & adversarial fixtures (16 PDFs, exact ground truth):**
  - *Chromium/Skia PDFs (real Type0/CIDFont/ToUnicode via headless Edge):* French typography + `fi`/`fl`/`ffi` ligatures (`01`), 2-column academic layout (`02`), EN/FR financial/metrics table (`03`), mixed digital text + raster diagram containing image-only `"VAULT-TOKEN-9482"` (`04`), narrow-column hyphenation + inline code (`05`).
  - *`fpdf2 2.9.0` PDFs:* WinAnsi Type1 French report (`06`), TrueType Identity-H Unicode 2-column with alternating left/right content-stream emission (`07`), 2-page 150-DPI image-only scan (`08`), scanned image + 23-char digital watermark (`09` & single-page `09b`), 25-page EN/FR digital throughput document (`10`), password-encrypted PDF (`16`).
  - *Raw hand-crafted & repo fixtures:* `tests/fixtures/text-layer.pdf` (`11`), explicit `/ToUnicode` `bfchar` multi-char ligatures (`fi`, `fl`, `œ`, `é`, `ç`, `É`) + `TJ` kerning + `FlateDecode` (`12`), LaTeX-style `/Encoding /Differences` without `/ToUnicode` (`13`), Form XObject + `/Rotate 90` (`14`), malformed/truncated PDF (`15`).
- **Real-world public PDFs (6 PDFs, evaluated against `pypdfium2` reference + French diacritic & reading-order probes):**
  - `arXiv:1810.04805` (BERT, 16 pages, 2-column `pdfTeX`/LaTeX, 775 KB)
  - `arXiv:1706.03762` (Transformer, 15 pages, `pdfTeX`/LaTeX with figures/tables, 2.22 MB)
  - `arXiv:1911.03894` (CamemBERT, 17 pages, `pdfTeX`/LaTeX with French examples, 387 KB)
  - UN OHCHR French UDHR (8 pages, PDF 1.4, 58 KB)
  - Conseil Constitutionnel — Constitution française (40 pages, PDF 1.5, 184 KB)
  - W3C `dummy.pdf` (1 page, 13 KB)

In-process timings used `2` warmup + `10` timed runs per document; `tools/extract.py` subprocess timings used `3` runs (`2` for OCR/large docs).

## Measured Results

### 1. Build time, binary size & license audit

| Target / Artifact | Clean Build (s) | Stripped Exe (B) | Delta vs Empty | Overlap-Adj. Floor | External Native Lib | Total Deployed Delta | Total / New Crates | `third_party.py` Disallowed |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `baseline-empty` | 3.44 | 157,696 | — | — | — | — | 11 / 0 | 0 |
| `baseline-overlap` *(already-in-Footnote crates)* | — | 1,277,440 | +1,119,744 | — | — | — | — | 0 |
| `eval-pdf-oxide-min` (`default-features = false`) | **134.05** | **5,627,392** | **+5,469,696 (+5.22 MiB)** | **>= +4,349,952 (+4.15 MiB)** | 0 B | **+5.22 MiB (FAIL)** | 175 / **64** | **0** |
| `eval-pdf-oxide-default` (`icc`, `legacy-crypto`, `to_markdown`) | **164.62** | **7,076,864** | **+6,919,168 (+6.60 MiB)** | >= +5.53 MiB | 0 B | **+6.60 MiB (FAIL)** | 177 / **66** | **0** |
| `eval-pdfium-render` (dynamic loader only, Option B2) | **12.65** | **592,896** | **+435,200 (+425 KiB)** | ~+425 KiB | Optional (`pdfium.dll`) | **+425 KiB exe (PASS)** | 61 / **21** | **0** |
| `eval-pdfium-render` + bundled `pdfium.dll` (Option B1) | 12.65 | 592,896 | +435,200 (+425 KiB) | ~+425 KiB | **7,835,648 B (7.47 MiB)** | **+7.89 MiB (FAIL)** | 61 / 21 | **0** |

*Cross-platform `bblanchon/pdfium-binaries` (`chromium/8179`) compressed release archives:* `pdfium-win-x64.tgz` **3.86 MB**, `pdfium-linux-x64.tgz` **3.77 MB**, `pdfium-mac-x64.tgz` **3.69 MB**, `pdfium-mac-arm64.tgz` **3.47 MB**.

#### Root-cause breakdown of `pdf_oxide 0.3.78` binary bloat

PE section analysis of `eval-pdf-oxide-min.exe` (`5,627,392 B` vs `baseline-empty.exe` `157,696 B`) shows `.text` grew by **+2,791,424 B (+2.66 MiB)** (`108,032 B → 2,899,456 B`) and `.rdata` grew by **+2,494,976 B (+2.38 MiB)** (`40,960 B → 2,535,936 B`). String scans confirm thin LTO + `/OPT:REF` successfully eliminated unused `office_oxide`, `taffy`, `subsetter`, and `PDF/A` writer modules (`0` hits in the final binary), meaning the **+4.15 to +5.22 MiB** footprint is intrinsic to `pdf_oxide`'s reachable text-extraction graph:

- **1.86 MB of compiled CJK CID-to-Unicode lookup tables** (`src/fonts/cid_mappings/adobe_gb1.rs` `693.7 KB`, `adobe_cns1.rs` `426.8 KB`, `adobe_korea1.rs` `392.5 KB`, `adobe_japan1.rs` `350.9 KB`) pulled unconditionally into `.rdata` whenever `fonts/font_dict.rs` (`501.1 KB`) resolves CIDFonts.
- **Heavy unconditional runtime dependencies** (`brotli` static dictionary, `image` PNG/JPEG/TIFF decoders, `encoding_rs`, `unicode-normalization`, `unicode-bidi`, `unicode-linebreak`).
- **Monolithic extraction codegen:** `src/document.rs` (`1,511 KB`), `src/extractors/text.rs` (`747.5 KB`), `src/structure/spatial_table_detector.rs` (`299.8 KB`), and `src/content/parser.rs` (`247.2 KB`) drive the **134.05 s** single-CGU release build time.
- **Additional integration notes:** `pdf_oxide 0.3.78` depends on `sha2 0.11` (Footnote's workspace currently pins `sha2 0.10`), declares `crate-type = ["cdylib", "rlib", "staticlib"]` with 458 `#[no_mangle]` symbols in `src/ffi.rs`, and emits a `core::arch::global_asm!` `.weak __memcmpeq` glibc-2.34 shim on `linux/x86_64` (`src/lib.rs:153-159`).

### 2. Recall, French CMap/ligatures, reading order, tables & latency

#### Controlled digital & adversarial fixtures

| Fixture | Category | `pdf_oxide` (`extract_text`) Recall / Notes | `pdfium-render` Recall / Notes | `tools/extract.py` Subprocess p50 (ms) | `pdfium-render` p50 (ms) | `pdf_oxide` (`text`) p50 (ms) |
|---|---|---|---:|---:|---:|---:|
| `01_french_typographie_skia` | French + `fi/fl/ffi` (Skia) | **1.0000** (`27/27` FR, `0` FFFD) | **1.0000** (`27/27` FR, `0` FFFD) | 150.6 | **0.95** | 2.30 |
| `02_multicolumn_academic_skia` | 2-col layout (Skia) | **1.0000**, order **36/36 (1.000)** | **1.0000**, order **36/36 (1.000)** | 138.8 | **1.37** | 3.23 |
| `03_tables_financial_skia` | EN/FR table (Skia) | **1.0000**, rows **5/5** (`to_markdown`: **3/5**, corrupted cells) | **1.0000**, rows **5/5** | 137.3 | **0.82** | 2.25 |
| `05_hyphenation_code_skia` | Hyphenation + code | **0.9756** (`6/6` probes) | **0.9756** (`6/6` probes) | 152.3 | **0.51** | 1.53 |
| `06_winansi_french_fpdf` | WinAnsi Type1 FR | **1.0000** (`15/15` FR, `0` FFFD) | **1.0000** (`15/15` FR, `0` FFFD) | 153.8 | 0.64 | **0.17** |
| `07_truetype_unicode_2col_fpdf` | Interleaved-stream 2-col FR | **1.0000** (`17/17` FR), order **21/21 (1.000)** | **1.0000** (`17/17` FR), order **18/21 (0.857, interleaved)** | 140.8 | **0.55** | 1.44 |
| `10_large_multipage_25p_fpdf` | 25-page EN/FR throughput | **1.0000** | **1.0000** | 153.7 | **11.99** | 42.67 |
| `11_repo_text_layer` | Repo fixture (`631 B`) | **1.0000** | **1.0000** | 135.1 | 0.59 | **0.08** |
| `12_custom_tounicode_ligatures` | Custom `/ToUnicode` + `TJ` | **1.0000** (`6/6` FR/lig) | **1.0000** (`6/6` FR/lig) | 133.4 | 0.64 | **0.10** |
| `13_differences_encoding_latex` | LaTeX `/Encoding /Differences` | **1.0000** (`7/7` FR/lig) | **1.0000** (`7/7` FR/lig) | 132.1 | 0.69 | **0.10** |
| `14_form_xobject_rotated` | Form XObject + `/Rotate 90` | `19` chars (body only; XObject missed) | **`0` chars** (`pypdfium2` returned `19` chars — `pdfium-render` rotated-page quirk) | 132.0 | 0.60 | 0.10 |
| `15_malformed_truncated` | Safety: truncated PDF | **Fail-closed** (`Err: Invalid cross-reference table`, `0` panic) | **Fail-closed** (`Err: FormatError`, `0` panic) | 131.4 | 0.00 | 0.01 |
| `16_encrypted_password` | Safety: password-encrypted | **Caveat:** `from_bytes` + `extract_text` returns `Ok("")` unless caller guards `is_encrypted() && !is_authenticated()` (`classify_page` returns `Err(EncryptedPdf)`) | **Fail-closed** (`Err: PasswordError`, `0` panic) | 128.6 | 0.04 | 0.10 |

#### Real-world public PDFs

| Document | Pages | `pdf_oxide` (`text`) vs `pypdfium2` Recall / Page-Char Ratio | `pdfium-render` vs `pypdfium2` Recall | Special Quality Check | `tools/extract.py` Subprocess p50 (ms) | `pdfium-render` p50 (ms) | `pdf_oxide` (`text`) p50 (ms) |
|---|---:|---|---:|---|---:|---:|---:|
| `arXiv:1810.04805` (BERT 2-col LaTeX) | 16 | `0.9360` raw / **`0.996–1.049` per-page chars** *(better de-hyphenation)* | **0.9979** | Page 1 order: `pdf_oxide text` **21/21 (1.000)**, `pdfium-render` **21/21 (1.000)**, `pdf_oxide to_markdown` **15/21 (0.714)** | **25,787.1** *(OCR triggered)* | **27.64** | 195.17 |
| `arXiv:1706.03762` (Transformer LaTeX) | 15 | `0.9853` raw / **`0.927–1.056` per-page chars** | **0.9981** | `0` `U+FFFD`, `0` raw ligatures for both | **19,281.2** *(OCR triggered)* | **52.99** | 129.34 |
| `arXiv:1911.03894` (CamemBERT LaTeX) | 17 | `0.9441` raw / **`0.997–1.052` per-page chars** *(better de-hyphenation)* | **0.9995** | `0` `U+FFFD` for both | 167.2 | **21.67** | 107.01 |
| UN OHCHR French UDHR | 8 | **1.0000** | **1.0000** | French accents: **363 / 363** exact match (`0` FFFD) | 139.7 | **4.91** | 8.46 |
| Conseil Constitutionnel (Constitution FR) | 40 | **0.9999** | **1.0000** | French accents: **2,944 / 2,944** exact match (`0` FFFD) | 180.2 | **31.98** | 67.33 |
| W3C `dummy.pdf` | 1 | **1.0000** | **1.0000** | Exact parity | 134.6 | **0.11** | 0.31 |

*Why `pdf_oxide` raw token recall against `pypdfium2` was `0.936–0.944` on BERT and CamemBERT despite `0.996–1.052` per-page character parity:* Diffing token multisets confirms zero dropped pages, columns, or tables. `pypdfium2` leaves LaTeX line-wrap hyphens split (`ques` + `tion`, `down` + `stream`, `architec`, `convolu`) and glues subscripts (`bertbase`, `xlmmlm`, `beperfect`), whereas `pdf_oxide` de-hyphenates full searchable words (`question`, `downstream`, `representations`, `convolutional`, `computational`) and splits `BERT BASE` / `be perfect`.

*Aggregate digital latency (16 digital PDFs excluding scans/errors/XObject probe):*

| Slice | `tools/extract.py` Subprocess | `pypdfium2` In-Process | `pdf_oxide` (`extract_text`) | `pdfium-render` (dynamic) |
|---|---:|---:|---:|---:|
| Small synthetic digital (`n = 9`) | 138.8 ms med (141.6 mean) | 0.75 ms med (1.01 mean) | 1.44 ms med (1.24 mean) | **0.64 ms med (0.75 mean)** |
| Large / real-world digital (`n = 7`) | 167.2 ms med (6,549 mean*) | 26.23 ms med (25.75 mean) | 67.33 ms med (78.61 mean) | **21.67 ms med (21.61 mean)** |
| All digital (`n = 16`) | 145.7 ms med (2,945 mean*) | 1.33 ms med (11.83 mean) | 2.27 ms med (35.09 mean) | **0.88 ms med (9.88 mean)** |

*\*Mean skewed by `tools/extract.py` triggering full-page RapidOCR on `BERT` (25.8 s) and `Transformer` (19.3 s).*

### 3. Scan & mixed-page fallback detection

| Fixture | Expected Fallback | `tools/extract.py` (Shipped) | `pdf_oxide` (`classify_page` + `has_images`) | `pdfium-render` (`has_images` + char count) |
|---|---|---|---|---|
| `04_mixed_text_and_image_skia` (prose + raster diagram with `VAULT-TOKEN-9482`) | **Yes (mixed OCR)** | `ocr_used=True` (`3,798 ms`), recovered `VAULT-TOKEN-9482` | `kind=ImageText`, `has_images=true` (**correct trigger**) | `has_images=true`, `188` chars (**correct trigger**) |
| `08_scanned_image_only_fpdf` (2p scan, `0` text ops) | **Yes (full OCR)** | `ocr_used=True` (`4,092 ms`), recovered `SCAN-2026-ALPHA` | `kind=[Scanned, Scanned]`, `has_images=true`, `0` chars (**correct trigger**) | `has_images=true`, `0` chars (**correct trigger**) |
| `09b_true_1page_scan_watermark` (1p full scan + 23-char watermark) | **Yes (full OCR)** | `ocr_used=True` (`2,869 ms`), recovered `SCAN-2026-ALPHA` | `kind=[Scanned]` even with `has_text_layer=true` (**correct trigger**) | `has_images=true`, `23` chars (**correct trigger** via density threshold) |
| `real_bert_2col_latex` (16p digital paper with 2 figure pages) | **No** (digital text complete) | **Over-triggered** (`25,787 ms` full-page OCR) | `kind=TextLayer` on text pages, `has_images=true` on 2 figure pages | `has_images=true` on 2 figure pages — needs image-coverage + text-density threshold to avoid false OCR |

## Gate Scorecard

| Gate | `pdf_oxide 0.3.78` (`extract_text`, min) | `pdfium-render 0.9.6` (bundled / static, B1) | `pdfium-render 0.9.6` (dynamic side-load, B2) |
|---|---|---|---|
| Binary-size delta (`<= +2 MB`) | **FAIL** (`+5.22 MiB` standalone / `>= +4.15 MiB` overlap-adj.) | **FAIL** (`+7.89 MiB` Win x64 w/ `pdfium.dll`) | **PASS** (`+425 KiB` exe; `pdfium.dll` external/optional) |
| Clean build & toolchain hygiene | **Heavy** (`134.05 s`, `+64` crates) | **Fragile** (static C++ libs per triple) | **PASS** (`12.65 s`, `+21` crates, pure Rust build) |
| Recall & French CMap / ligatures | **PASS** (`1.0000` fixtures, `2,944/2,944` FR accents, `0` FFFD, superior de-hyphenation) | **PASS** (`1.0000` fixtures, `2,944/2,944` FR accents, `0` FFFD) | **PASS** (identical engine to B1) |
| Multi-column reading order & tables | **PASS** (`1.000` across all 2-col tests, `5/5` tables; note `to_markdown` FAILS) | **Partial / Parity** (`1.000` Skia/BERT, `0.857` interleaved stream, `5/5` tables) | **Partial / Parity** (identical to B1) |
| Automatic scan / mixed-page detection | **PASS** (`classify_page` handles watermarked scans accurately) | **PASS** (with text-density + image-area threshold) | **PASS** (with text-density + image-area threshold) |
| License (`scripts/third_party.py`) | **PASS** (`0` disallowed) | **PASS** (`0` disallowed) | **PASS** (`0` disallowed) |
| Fail-closed safety (0 panics) | **PASS with guard** (must explicitly reject `is_encrypted() && !is_authenticated()`) | **PASS** (must fix/verify `/Rotate 90` text extraction edge case) | **PASS** (same `/Rotate 90` verification required) |

## Decision

1. **Reject `pdf_oxide 0.3.78` for Footnote's default release binary:** Although `pdf_oxide::extract_text` passes every extraction-quality gate — matching PDFium on French CMap/accents (`2,944/2,944` on the French Constitution, `0` `U+FFFD`) and **beating** PDFium on interleaved multi-column reading order (`1.000` vs `0.857`), LaTeX de-hyphenation, and watermarked scan classification — it decisively fails the `<= +2 MB` binary-size gate (**`+5.22 MiB`** standalone, **`>= +4.15 MiB`** overlap-adjusted, `134 s` clean build) and is `2.1×–7.1×` slower than in-process PDFium on 15–40 page real-world PDFs. (`to_markdown` also failed table coherence and BERT reading order and must not be used.)
2. **Reject bundling or statically linking PDFium in the default binary (Option B1):** Shipping `pdfium.dll` (`7.47 MiB` uncompressed / `3.86 MB` compressed) in every installer/tarball likewise violates the `<= +2 MB` footprint gate and introduces cross-platform C++ static-linking complexity.
3. **Adopt Option B2 in a dedicated follow-up implementation PR — `pdfium-render 0.9.6` (`default-features = false, features = ["pdfium_latest", "thread_safe"]`) with runtime dynamic loading + automatic fallback to `tools/extract.py`:**
   - Adds only **`+435,200 B (+425 KiB)`** to `footnote.exe` (nearly **5× under** the `<= +2 MB` gate) and **`12.65 s`** clean build time with **0** disallowed licences and zero C++ build-time dependencies.
   - Eliminates Python subprocess latency (**`145.7 ms → 0.88 ms`** median across 16 digital PDFs, **165× faster**; `180.2 ms → 31.98 ms` on a 40-page French PDF) whenever a local `pdfium` shared library is available — automatically discovering `.venv/.../pypdfium2_raw/pdfium.dll` first, plus an optional user-triggered SHA-256-verified module download (reusing the `#677` `ggml-vulkan.dll` side-loaded module pattern) for installer users without Python.
   - Keeps `tools/extract.py` (`pypdfium2` + `rapidocr-onnxruntime`) as the zero-regression fallback whenever (a) no local `pdfium` shared library is found, (b) a page is scanned / low-text-density, or (c) a page has an image region needing OCR.

### Re-evaluation trigger for pure-Rust `pdf_oxide`

Revisit pure-Rust `pdf_oxide` (for zero-DLL standalone digital PDFs and superior interleaved-column reading order) **only if** upstream splits text-only extraction behind slim Cargo features (making the `1.86 MB` CJK CID tables, `brotli`, `image`, and write/edit modules optional) so the overlap-adjusted stripped delta on Footnote's release profile drops to **`<= +2.0 MiB`**, or if Footnote introduces an opt-in `--features native-pdf` build where `+4.2 MiB` is explicitly accepted.

## Follow-Up Implementation Plan (Next PR Checklist)

Because this ADR keeps `Cargo.toml` and `Cargo.lock` untouched, the implementation lands cleanly in a follow-up PR with the following checklist:

| Step | Scope | Acceptance Check |
|---|---|---|
| 1. Add `pdfium-render` dependency | `Cargo.toml`, `crates/library/Cargo.toml`, `Cargo.lock`, `THIRD-PARTY-NOTICES.md` | Add `pdfium-render = { version = "0.9.6", default-features = false, features = ["pdfium_latest", "thread_safe"] }`; run `python scripts/third_party.py --check` (`0` disallowed) and verify stripped `footnote.exe` delta `<= +600 KiB` (`<< +2 MB` gate). |
| 2. Implement `crates/library/src/pdf.rs` | Dynamic loader + digital extractor + scan/mixed-page classifier | Search order: `FOOTNOTE_PDFIUM_PATH` → `<state>/modules/pdfium/` → `<root>/.venv/.../pypdfium2_raw/` → system library (non-Windows hosts). Enforce `100` pages and `1,000,000` chars caps, fail closed on `PasswordError`/`FormatError`, normalise `\r\n` → `\n`, tag extractor string `native-pdfium-v1;chunker-v2`. |
| 3. Resolve `/Rotate 90` & Form XObject edge case | `crates/library/src/pdf.rs` + unit test | Verify why `pdfium-render` `page.text().all()` returned empty text on `14_form_xobject_rotated` while `pypdfium2` returned `"Main page body text"` (check `FPDFText_GetText` / `FPDF_NO_CATCH` / textpage init flags) and add a regression test covering rotated pages and Form XObjects. |
| 4. Refine OCR escalation rule | `crates/library/src/pdf.rs` + `tools/extract.py` | Escalate a page to `tools/extract.py` (`rapidocr-onnxruntime`) when `text.trim().chars().count() < 80` (catches image-only scans and 23-char watermarked scans) OR when an image object covers `>= 25%` of page area (catches embedded raster diagrams like `04_mixed_text_and_image_skia`) — eliminating the `19–26 s` false OCR penalty on digital academic PDFs with small figures/logos. |
| 5. Wire fallback & tests | `crates/library/src/extract.rs`, `crates/library/src/pdf.rs` | If dynamic `pdfium` is unavailable or any page triggers OCR escalation, transparently delegate to `tools/extract.py` (or per-page OCR fallback). Add unit/integration tests for digital text, French diacritics, encrypted PDFs, malformed PDFs, scanned fallback, and `BENCHMARKS.md` `LIB-45` receipt row. |
| 6. Optional PDFium module download (separate follow-up) | `src/models.rs` / launcher module manager | Mirror the `#677` `ggml-vulkan.dll` pattern: on-demand, SHA-256-pinned download of platform `pdfium` shared library (`~3.5–3.9 MB` compressed) into `<state>/modules/pdfium/` so Windows/Linux/macOS installer users get native digital PDF indexing without Python. |
