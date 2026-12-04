# Installer component sizes and decisions

Issue #387. Measured 4 December 2026 from the locally installed Windows 0.16.0 files. This is a design note; it does not change packaging or runtime behavior.

## Measurement boundary

The installation at `%LOCALAPPDATA%\Programs\footnote` contains 23 current files totaling **85,544,228 B (81.58 MiB)**. The sum excludes `.replaced-*` upgrade backups. `footnote.exe --version` reports `0.16.0`; its SHA-256 is `4B0C10CD4E503BB8A72371E32A741BFB787B2D6E0BA5BEDB586F861E5657A0D5`.

These are installed file lengths, not compressed download sizes. The release installer executable is not present locally, so its compressed size is unknown. The installed uninstaller is included in the directory total. The Linux measurement below is a local release-profile build, not an installed package or published release artifact.

## Windows measurements

| Component | Bytes | MiB | Packaging decision |
|---|---:|---:|---|
| `footnote.exe` | 51,476,480 | 49.10 | Built in. Core engine and current feature-enabled executable; no feature removal in this issue. |
| `footnote-launcher.exe` | 6,664,704 | 6.36 | Built in. Starts the tray app and provides the desktop entry point. |
| VC++ runtime (`vcruntime140*.dll`, `msvcp140*.dll`, `vcomp140.dll`) | 961,168 | 0.92 | Built in. The installer deploys these app-local for clean Windows machines. |
| llama/ggml shared libraries (`llama-common.dll`, `llama.dll`, `ggml.dll`, `ggml-base.dll`) | 11,528,192 | 10.99 | Optional side download when GGUF inference is selected; keep with the CPU backend modules. |
| CPU backend modules (all nine `ggml-cpu-*.dll`) | 9,772,544 | 9.32 | Optional side download. Supply only the backend selected for the machine. |
| `unins000.exe` + `unins000.dat` | 5,137,982 | 4.90 | Keep in the installed footprint for uninstall and upgrade support. |
| `INSTALLER-README.md` | 3,158 | 0.00 | Keep; below the 1 MB decision threshold. |
| **Installed directory total** | **85,544,228** | **81.58** | Includes all rows above. |

The four shared llama/ggml libraries and nine CPU backends total **21,300,736 B (20.31 MiB)**. Their measured individual sizes are:

| DLL | Bytes |
|---|---:|
| `llama-common.dll` | 8,082,432 |
| `llama.dll` | 2,706,944 |
| `ggml-base.dll` | 679,424 |
| `ggml.dll` | 59,392 |
| `ggml-cpu-alderlake.dll` | 1,100,800 |
| `ggml-cpu-cannonlake.dll` | 1,203,712 |
| `ggml-cpu-cascadelake.dll` | 1,203,712 |
| `ggml-cpu-haswell.dll` | 1,102,848 |
| `ggml-cpu-icelake.dll` | 1,203,712 |
| `ggml-cpu-sandybridge.dll` | 1,073,664 |
| `ggml-cpu-skylakex.dll` | 1,203,712 |
| `ggml-cpu-sse42.dll` | 839,680 |
| `ggml-cpu-x64.dll` | 840,704 |

LLVM's section table totals 51,473,729 B, including 31,193,219 B in `.text` and 18,045,166 B in `.rdata`. The executable's import table includes `ggml-base.dll`, `ggml.dll`, and `llama.dll`. Moving those files out of the installation therefore requires deferring those imports until GGUF inference is selected. The section table cannot attribute linked code to individual crates or grammars in this stripped executable.

## Linux measurement

Built locally on 4 December 2026 from source commit `e8e5f218deee9d5d3416c206aec956d8ac6d6059`. The artifact reports `footnote 0.16.0`. Variant: `x86_64-unknown-linux-gnu`, `dist` profile, `footnote` binary, default product features plus `llama`, matching the Linux release target and feature selection. Build host: Debian GNU/Linux 13.5 WSL, x86_64, glibc 2.41, Rust/Cargo 1.100.0. The official Linux release job uses Ubuntu 24.04; this is a representative local build, not that job's artifact. The binary's highest required GLIBC symbol version is 2.39.

| Component | Bytes | MiB | Boundary |
|---|---:|---:|---|
| `footnote` ELF executable | **57,886,600** | **55.20** | Exact file length; SHA-256 `b5f01dba55bc1add92b6683924686f8faabf7a0208048cdb41b928ba406a5119`. The executable was built but not installed. This is the main installed-file equivalent, not a measured total install directory. |

`ldd` reports `libgomp.so.1`, `libstdc++.so.6`, `libgcc_s.so.1`, `libm.so.6`, `libc.so.6`, and the dynamic loader as system dependencies; they are not bundled in the measured executable or counted as Footnote-installed files. No Linux installer was run and the active installation was not changed.

The largest ELF sections are `.text` (36,513,826 B), `.rodata` (9,450,149 B), `.eh_frame` (4,980,852 B), and `.rela.dyn` (2,776,776 B). These section sizes do not identify the linked bytes contributed by individual crates or grammars.

No local `footnote-x86_64-unknown-linux-gnu.tar.xz` release archive was available, and `dist` is not installed in WSL. The compressed Linux artifact size is unknown and was not estimated. No upper or lower estimate is used.

## Built-in and optional decisions

- **llama.cpp/GGUF runtime:** move the four measured shared libraries and the one selected CPU backend behind the shared optional-module mechanism in #388. The current installer manifest copies every DLL in `ModulesDir`, so it ships all nine backends. Preserve GGUF support; this decision requires an engine/module integration that can load the optional runtime. No implementation is part of #387.
- Keep **ONNX Runtime** built in for the default embedding models. The search crate depends on `ort` and `ort-sys`. Model files live outside the measured program directory.
- **Tree-sitter grammars:** keep the current built-in set pending per-grammar linked-size evidence and a language-usage decision. Grammar crates are dependencies of `footnote-code`, but this checkout has no linker map or symbol-size report that can separate their contribution. C++ grammar work already has issue #386; do not duplicate it.
- **PDF/OCR:** keep the current optional, on-demand arrangement outside the Windows installer. `installer/footnote.iss` does not package PDFium or Python/OCR helpers, and none was present in the installed program directory. Their sizes were not measured. PDFium can come from the user's existing Python environment or the state `modules/pdfium` directory; OCR can use the existing extraction helper path.
- **VC++ runtime:** keep app-local. The measured 961,168 B provides runtime dependencies on a clean Windows install.

## Scoped first-install target

For the installed Windows program directory only, subtracting the measured 21,300,736 B optional llama/ggml DLL payload from the current 85,544,228 B gives a **61.27 MiB ceiling (64,243,492 B)**, a 24.9% reduction. This is a byte-for-byte target calculation that holds the current engine, launcher, runtime, uninstaller, and README sizes fixed. It is not a forecast of the rebuilt executable or generated uninstaller. The actual engine must retain GGUF support through the optional module design, and the installer must be rebuilt and measured before claiming an achieved size.

No compressed setup target is stated: no local `Footnote-Setup-*-x64.exe` artifact was available. The Linux executable measurement above does not establish a compressed archive target.

## Evidence and commands

- Installed artifacts: `%LOCALAPPDATA%\Programs\footnote\` (queried with `Get-ChildItem -File`; `.replaced-*` excluded); version: `& "$env:LOCALAPPDATA/Programs/footnote/footnote.exe" --version`; hash: `Get-FileHash .../footnote.exe -Algorithm SHA256`.
- Installer contents: [`installer/footnote.iss`](../installer/footnote.iss) and [`installer/README.md`](../installer/README.md). The Inno Setup manifest's `ModulesDir\*.dll` entry explains why all nine CPU backends are installed.
- Engine sections and imports: `llvm-size --format=sysv "$env:LOCALAPPDATA/Programs/footnote/footnote.exe"` and `llvm-objdump -p "$env:LOCALAPPDATA/Programs/footnote/footnote.exe"`.
- Default runtime dependencies: `cargo tree --locked -e normal -i ort-sys`.
- Linux build: `ORT_LIB_PATH="$HOME/.cache/ort.pyke.io/dfbin/x86_64-unknown-linux-gnu/02aac0d3b4927026292088986d7a377c657c88761b1c068be217a67b35447678" CARGO_NET_OFFLINE=true RUSTC_WRAPPER= CARGO_TARGET_DIR="$HOME/target-footnote-size-387-linux" cargo build --offline --locked --profile dist --bin footnote --features llama --target x86_64-unknown-linux-gnu -j 2`; the cached ONNX archive SHA-256 is `184360CECB39400BC59F98269ED179F4925BF75DD11BE084604F4070EDBF1493`.
- Linux executable: `$HOME/target-footnote-size-387-linux/x86_64-unknown-linux-gnu/dist/footnote`; measured with `stat -c '%s'`, `file`, `sha256sum`, and `size -A`; version with `footnote --version`; system dependencies with `ldd`; GLIBC floor evidence with `readelf --version-info`.
- Existing mechanism and related work: #388 is the shared optional-module dependency; #386 covers the C++ grammar; #674/#677 are the Vulkan module precedent.

## Follow-up issues

- #388 provides the shared verification and download mechanism.
- #386 tracks the optional C++ grammar.
- #458 tracks the optional GGUF runtime and selected CPU backend, including Windows and Linux first-install measurements.
- Defer a per-language grammar issue until linked sizes and language-use evidence justify a split. No OCR/PDF packaging issue is proposed because those helpers are already outside the installer and their local artifact sizes were unavailable.
