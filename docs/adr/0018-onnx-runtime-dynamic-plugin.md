# ADR 0018: ONNX Runtime (`ort`) `load-dynamic` side plugin evaluation

Proposed 15 December 2026. Issue #649 (follow-up to [ADR 0017](0017-light-first-install-and-side-downloads.md)).

## Context

In [ADR 0017](0017-light-first-install-and-side-downloads.md), unattributed C/C++ static libraries—dominated by `ort-sys` (`onnxruntime.lib`, `359.95 MB` pre-link)—were identified as the single largest contributor inside `footnote.exe` (`50.11 MiB` at `0.18.0`). Moving `ort` from static linking (`download-binaries`) to `load-dynamic` (`onnxruntime.dll` / `libonnxruntime.so` / `libonnxruntime.dylib` via `#388` signed plugins) was projected to save ~20–25 MiB.

This ADR records the implementation of the opt-in `ort-dynamic` feature and `"onnxruntime"` `#388` plugin, the measured Windows release binary size delta, dynamic loading behavior, and the rollout recommendation.

## Implementation

1. **Opt-in Cargo feature (`ort-dynamic`):**
   - `Cargo.toml` and `crates/search/Cargo.toml` define `ort-dynamic = ["ort/load-dynamic"]` (which enables `ort-sys/disable-linking` and skips static linking of `onnxruntime.lib`).
   - **Default builds are unchanged:** `default = ["library", "memory", "code"]` keeps `ort` statically linked via `download-binaries`, preserving offline first-run embeddings and all default tests with zero regression.
2. **Signed `#388` plugin (`"onnxruntime"`):**
   - Registered in `src/plugins.rs` (`ONNXRUNTIME = "onnxruntime"`, ABI version `1`, platform assets `onnxruntime.dll` / `libonnxruntime.so` / `libonnxruntime.dylib`, `InstallKind::PluginDir` → `<state>/plugins/onnxruntime/`).
   - Supports offer-first consent, SHA-256 + Ed25519 signature verification, offline `--from` install, `verify`, and `remove`.
3. **Dynamic library resolution (`crates/search/src/encoder.rs`):**
   - Under `#[cfg(feature = "ort-dynamic")]`, `ort_env()` resolves the library via:
     1. `ORT_DYLIB_PATH` environment override (checked with `footnote_core::no_links` and regular-file metadata);
     2. Verified `<state>/plugins/onnxruntime/<asset>` (checked with `no_links`, company policy `plugin_policy_at`, `installed.json` receipt for id/ABI/engine version/platform, and streamed SHA-256 verification).
   - Initializes ONNX Runtime once per process via `ort::init_from(&dylib)?.with_telemetry(false).build()`.
   - When neither `ORT_DYLIB_PATH` nor a verified plugin is present, `ort_env()` fails closed with an actionable message pointing to `footnote plugins install onnxruntime --yes` or `ORT_DYLIB_PATH`.

## Measured Windows binary size delta

Built on Windows `x86_64` (`[profile.release]`: `opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `CARGO_TARGET_DIR=D:\t\fn-649`, `--locked`):

| Build (`footnote.exe`) | Features | Size (Bytes) | Size (MiB) | Delta |
|---|---|---:|---:|---|
| Default (static `ort`) | `library,memory,code` | 52,445,696 | 50.02 | Baseline |
| Dynamic (`ort-dynamic`) | `library,memory,code,ort-dynamic` | 29,899,776 | 28.51 | **−22,545,920 B (−21.50 MiB / −42.99%)** |

### `dumpbin /SUMMARY` section comparison

| Section | Static (`footnote-static.exe`) | Dynamic (`footnote-ort-dynamic.exe`) | Delta |
|---|---:|---:|---:|
| `.text` | `0x1E72000` (31,924,224 B / 30.45 MiB) | `0xFB7000` (16,478,208 B / 15.71 MiB) | −15,446,016 B (−14.73 MiB / −48.38%) |
| `.rdata` | `0x1163000` (18,231,296 B / 17.39 MiB) | `0xBB5000` (12,275,712 B / 11.71 MiB) | −5,955,584 B (−5.68 MiB / −32.67%) |
| `.pdata` | `0x153000` (1,388,544 B / 1.32 MiB) | `0xEB000` (962,560 B / 0.92 MiB) | −425,984 B (−416 KiB) |
| `.data` | `0x73000` (471,040 B / 460 KiB) | `0xE000` (57,344 B / 56 KiB) | −413,696 B (−404 KiB) |
| `.reloc` | `0x74000` (475,136 B / 464 KiB) | `0x23000` (143,360 B / 140 KiB) | −331,776 B (−324 KiB) |

Removing static `onnxruntime.lib` cuts `footnote.exe` by **21.50 MiB (−42.99%)**, bringing the Windows installed directory from `~62.3 MiB` down to `~40.8 MiB`—right in line with ADR 0017's ~37–42 MiB long-term target.

## Dynamic loading behavior

- **Zero overhead when embeddings are not invoked:** `ort::init_from` runs lazily on first `ort_env()` / `onnx_session()` call; lexical-only commands (`status`, `plugins list`, keyword search) do not load `onnxruntime.dll`.
- **Fail-closed verification:** Every process verifies the plugin receipt (`id`, `version`, `abi_version`, `platform`, `sha256`), company policy, and `no_links` before `libloading` opens the shared library.
- **Override path:** `ORT_DYLIB_PATH` allows enterprise/system-installed ONNX Runtime libraries while still enforcing `no_links` and regular-file checks.

## Rollout recommendation

1. **Keep `ort-dynamic` opt-in for now (do not flip the default yet):**
   - Default builds (`footnote.exe` without `ort-dynamic`) remain statically linked so first-run ONNX embeddings (`bekko-a8m`, `gte-small`) work offline out of the box without requiring a separate plugin download.
2. **Next steps before considering a default flip:**
   - Wire signed `onnxruntime` shared library artifacts (`onnxruntime.dll`, `libonnxruntime.so`, `libonnxruntime.dylib` matching `ort` 2.0.0-rc.15 / ORT 1.31 API 31) into the release pipeline (`scripts/plugins_manifest.py`).
   - Add first-run consent/onboarding UX for missing `onnxruntime` (or bundle `onnxruntime` only in the full installer while keeping slim/CLI archives dynamic).
