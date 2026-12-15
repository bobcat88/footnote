# Installer component sizes and decisions

Issue #387. Measured 4 December 2026 from the locally installed Windows 0.16.0 files. This was a design note; #458 then made the GGUF runtime optional, and [its result](#result-of-458-the-gguf-runtime-is-optional) is measured below. The post-#458 `0.18.0` crate-level breakdown, component decisions, and follow-up plan are recorded in [ADR 0017](adr/0017-light-first-install-and-side-downloads.md).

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

## Result of #458: the GGUF runtime is optional

Measured 9 December 2026. "Before" is `main` at `224470ff`; "after" is the #458 branch. Both are built the same way on the same machine, so the difference is the change alone. The 0.16.0 measurements above are kept as history.

The engine no longer links llama.cpp. GGUF models run on the optional GGUF runtime: `crates/gguf-runtime`, llama.cpp behind a versioned C ABI in a shared library. It is downloaded with consent as the signed plugin `gguf-runtime`, together with the one ggml CPU module that ggml would choose for the processor. The engine loads it from `<state>/plugins/gguf-runtime/` only after it has checked the receipt (engine version, ABI, platform), each file's SHA-256 and the company policy. It also refuses a plugin folder that holds a library the receipt does not list. `llama-common.dll`, which the old installer shipped (8,131,072 B), is imported by nothing the runtime needs, so it is no longer shipped anywhere.

### Windows

Engine: `cargo build --release --locked --features gpu-module`, the installer's engine. Installer: Inno Setup 6 with `installer/footnote.iss` from each tree. Both installers use the same launcher (a local build, 10,773,504 B, larger than the release launcher), the same VC++ runtime (961,168 B) and the same README (3,686 B).

| Artifact | Before | After | Change |
|---|---:|---:|---:|
| `Footnote-Setup-0.17.0-x64.exe` (the download) | **19,139,278 B** (18.25 MiB) | **16,284,325 B** (15.53 MiB) | −2,854,953 B (−14.9%) |
| Files the installer copies (program folder without the generated uninstaller) | 85,575,926 B, 21 files | 63,801,590 B, 8 files | −21,774,336 B (−25.4%) |
| `footnote.exe` | 52,017,664 B | 52,063,232 B | +45,568 B (the loader and its checks) |
| llama.cpp libraries beside the engine (`llama`, `ggml`, `ggml-base`, `llama-common`) | 11,588,608 B | none | −11,588,608 B |
| CPU modules (all nine `ggml-cpu-*.dll`) | 10,231,296 B | none | −10,231,296 B |

Setup SHA-256: before `8254c40b77ebcaa064b2bdf70dbc191a96e0c1e569899fbb09acd781780df5be`, after `4584bc3032c3ce0733fc7394adf5d20ef6c401495c96d1d1c2f1eb60670c2fef`. These are local builds, not release artifacts.

Startup imports (`llvm-objdump -p footnote.exe`, `DLL Name` lines). Before, the import table includes `ggml-base.dll`, `ggml.dll` and `llama.dll`. After, the engine imports only system and VC++ runtime DLLs: `ntdll`, `kernel32`, `bcryptprimitives`, `OLE32`, `SHELL32`, `advapi32`, `bcrypt`, `crypt32`, `version`, `userenv`, `ws2_32`, `MSVCP140`, `MSVCP140_1`, `VCRUNTIME140`, `VCRUNTIME140_1`, `dbghelp`, `setupapi` and the `api-ms-win-*` sets. No line of the full dump, delay imports included, matches `llama` or `ggml`. The installer job checks this on every build.

The optional download on Windows, only for someone who selects a GGUF model:

| File | Bytes |
|---|---:|
| `footnote_gguf.dll` (the runtime) | 279,552 |
| `llama.dll` | 2,692,096 |
| `ggml-base.dll` | 704,000 |
| `ggml.dll` | 61,440 |
| One `ggml-cpu-<variant>.dll` | 848,384 (`sse42`) to 1,274,880 (`cascadelake`, `icelake`) |
| **Total** | **4,585,472 to 5,011,968** (4,889,088 with `alderlake`, the module chosen on the measuring machine) |

The release job builds the runtime with `--features vulkan` so that the Vulkan module comes from the same ggml. Its file sizes may differ slightly from this local build without Vulkan.

### Linux

Engine: `cargo build --locked --profile dist --bin footnote --features llama --target x86_64-unknown-linux-gnu`, as the Linux release builds it, on Debian 13 WSL with Rust 1.100. The size of dist's `.tar.xz` archive was not measured. The compressed figure below is `xz -6` of the executable alone.

| Artifact | Before | After | Change |
|---|---:|---:|---:|
| `footnote` ELF executable | **58,692,872 B** | **54,041,712 B** | −4,651,160 B (−7.9%) |
| `xz -6` of the executable | 14,577,560 B | 13,200,804 B | −1,376,756 B (−9.4%) |
| System libraries it needs (`ldd`) | `libgomp`, `libstdc++`, `libgcc_s`, `libm`, `libc` | `libstdc++`, `libgcc_s`, `libm`, `libc` | `libgomp` is now needed by the runtime only |

SHA-256: before `f4983d6c1283fd51fca0d8a24adaea9adf95836f4b0775ab2b8d43c0128232cd`, after `12f7b0cfe44e00b6ef77a4cc867fedf9e0fd1ee098f1b0e80dd29f6e0a741110`.

The optional download on Linux. The libraries are stripped with `strip --strip-unneeded`, as the release job does; the dynamic symbols stay:

| File | Bytes |
|---|---:|
| `libfootnote_gguf.so` (RUNPATH `$ORIGIN`) | 491,256 |
| `libllama.so` | 4,093,960 |
| `libggml-base.so` | 838,024 |
| `libggml.so` | 47,648 |
| One `libggml-cpu-<variant>.so` | 919,616 (`x64`) to 1,595,296 (`cascadelake`, `icelake`) |
| **Total** | **6,390,504 to 7,066,184** |

The Linux build has 14 CPU modules. `sapphirerapids` (1,849,472 B) is never chosen: AMX detection is not stable in Rust 1.100, so an AMX processor gets the best AVX-512 module instead, which it also runs.

### Verification

- The engine's loader and the plugin manager are tested for: the offer without consent (no request), consent, decline, removal, a forbidding company policy, a bad signature or another key, a signature for another version, a manifest without a file or with another ABI, a tampered download, a tampered or extra file on disk, another engine version, ABI or platform in the receipt, and a CPU module the processor cannot run. Every refusal happens before placement or before load (`src/plugins.rs`, `crates/search/src/llama.rs`).
- `crates/search/tests/gguf_runtime.rs` installs a real runtime build in a test state folder and loads, inspects and embeds with a one-layer BERT GGUF model that the test writes. It passed on Windows and on Linux, with stripped libraries.
- From a folder holding only `footnote.exe` and the VC++ runtime, with a fresh state folder, the release engine ran `--version`, `status`, `plugins list` and `models list`, and embedded with both default ONNX models (`bekko-a8m`, `gte-small`) without an error. `models install jina-v5-nano` returned the runtime's offer and created nothing.

## Built-in and optional decisions

- **llama.cpp/GGUF runtime:** done in #458. The runtime and the one CPU module for the machine are the optional plugin `gguf-runtime` (#388 mechanism). The installer ships neither, and `llama-common.dll` is no longer shipped at all. GGUF support is preserved; see the result section above.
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
- #458 made the GGUF runtime and the selected CPU backend optional; the Windows and Linux first-install measurements are in the result section above.
- Defer a per-language grammar issue until linked sizes and language-use evidence justify a split. No OCR/PDF packaging issue is proposed because those helpers are already outside the installer and their local artifact sizes were unavailable.
