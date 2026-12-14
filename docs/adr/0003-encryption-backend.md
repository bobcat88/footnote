# ADR 0003: Encryption backend — pure-Rust crypto provider for SQLCipher 4

Proposed 25 November 2026. Issue #54 (Epic #8).

## Context

Footnote's personal memory encryption (`--features encryption`) currently compiles SQLCipher 4.20.0 against a vendored build of OpenSSL 3.6.3 (`crates/search/Cargo.toml:18` enables `rusqlite/bundled-sqlcipher-vendored-openssl` and `rusqlite/codec`). Reverse dependency resolution (`cargo tree --locked --features encryption --invert openssl-src`) confirms that `openssl-src 300.6.1+3.6.3` enters the workspace dependency graph **solely** through this feature.

### Current implementation surface

The existing experimental encryption primitive is clean and tightly bounded:

| Component | Location | Responsibility |
|---|---|---|
| Storage opener & copy | `crates/search/src/store.rs:86-256` | `open_encrypted`, `open_encrypted_existing`, `keyed_connection` (`PRAGMA cipher_version`, `c.key(MAIN_DB, "x'<64 hex>'")`, `PRAGMA temp_store=MEMORY` + `TEMP_STORE!=0` guard, `PRAGMA cipher_status=1`), and `copy_encrypted` (read-only URI `ATTACH` + `SELECT sqlcipher_export(...)` + `integrity_check` + `foreign_key_check` + atomic `persist_noclobber`) |
| Lexical index guard | `crates/search/src/lexical.rs:190-207,283-339` | Queries `PRAGMA cipher_status` and `PRAGMA cipher_salt` (fail-closed); when encrypted, builds Tantivy purely in RAM (`Index::create_in_ram(schema)`) and never writes a `.tantivy` directory to disk |
| Semantic cache guard | `crates/search/src/semantic/rebuild.rs:851,1150` | Queries `PRAGMA cipher_status`; excludes encrypted databases from the global content-addressed embedding cache |
| OS key store | `crates/memory/src/windows_keystore.rs` | Stores 32-byte keys in Windows Credential Manager under `Footnote/PersonalMemory/v1/<32-hex-id>`, wipes native `CREDENTIALW` blobs on `Drop`, returns `Zeroizing<[u8; 32]>` |
| Recovery material | `crates/memory/src/recovery.rs` | Backend-agnostic `footnote-recovery-v1:<64 hex>:<16 hex SHA-256 checksum>` text and QR matrix (in-repo encoder with wiped buffers, [ADR 0016](0016-in-repo-qr-encoder-for-recovery-key.md); `Zeroizing`) |
| Personal store lifecycle | `crates/memory/src/personal_store.rs`, `src/app.rs:51-88`, `src/personal.rs` | `trait Keys` abstraction, crash-safe `create_new` / `open_existing` / `backup` / `restore_new` / `recovery_text`, Windows Error Reporting `WER_FAULT_REPORTING_FLAG_NOHEAP`, CLI subcommands |
| Tests & CI | `crates/search/tests/encrypted_store.rs`, `crates/memory/tests/recovery.rs`, `tests/personal_cli.rs`, `.github/workflows/ci.yml:113-115` | End-to-end encrypted open, WAL backup, concurrent transaction isolation, QR scan round-trip, and CLI/MCP checks; CI currently runs encryption clippy on Windows only, and `dist-workspace.toml:26` omits `encryption` from release binaries |

### Problem

Vendoring OpenSSL 3.6.3 from source creates four concrete blockers before live migration (#22, legacy #129), recovery rehearsal (#23, legacy #130), macOS/Linux key stores (#24), and the independent security review (#25, legacy #134):

1. **Build time & fragility:** On a 24-logical-CPU Windows 11 reference machine (Intel Core Ultra 7 270K Plus), a clean `cargo check --locked` takes **39.21 s**, whereas `cargo check --locked --features encryption` takes **536.56 s (8 m 56 s)** — a **+497.35 s (13.7×)** penalty caused almost entirely by `openssl-src` running Perl `./Configure` and single-threaded MSVC `nmake` over OpenSSL's C/assembly tree.
2. **External build prerequisites:** Compiling `openssl-src` on Windows requires Perl (e.g., Strawberry Perl) and optionally NASM on `PATH` in addition to a C compiler. Linux and macOS CI/release runners must also carry Perl + OpenSSL build dependencies.
3. **Cryptographic attack surface & binary size:** Shipping OpenSSL 3.6.3 solely for AES-256-CBC, HMAC-SHA512, PBKDF2, and CSPRNG pulls in a ~500k-LOC C/assembly codebase with frequent CVE churn (mostly in TLS/X.509/ASN.1/CT/PQC code Footnote does not call — linker output shows unused OpenSSL provider objects such as `ct_sct.obj` and `slh_wots.obj` pulled into `libcrypto`) and adds **+4,439,040 B (+4.23 MiB)** to the stripped release binary.
4. **Already-present Rust crypto:** `Cargo.toml:46` already ships `ring 0.17.14` (Ed25519 bundle signing and `rustls`), `getrandom 0.4.3`, `sha2 0.10`, and `zeroize 1.9.2`, and `Cargo.lock` already pins `sqlcipher-src 420.0.0+sqlcipher-4.20.0-sqlite-3.54.1-libtomcrypt-1.18.2`.

## Options Evaluated

Five concrete alternatives were evaluated and prototyped against the current `bundled-sqlcipher-vendored-openssl` baseline:

1. **Option 1a — SQLCipher with OS / system crypto (`rusqlite/bundled-sqlcipher`, no vendored OpenSSL):**
   - Uses `libsqlite3-sys 0.40.0`'s existing `bundled-sqlcipher` feature.
   - Inspecting `libsqlite3-sys-0.40.0/build.rs:214-272` confirms it selects Apple `CommonCrypto` (`-DSQLCIPHER_CRYPTO_CC`) **only** on macOS/iOS, links dynamic `libcrypto` on Linux, and **panics on Windows** unless `OPENSSL_DIR` points to a pre-installed OpenSSL tree. It does not eliminate OpenSSL on Windows or Linux and creates three different crypto stacks across platforms.
2. **Option 1b — SQLCipher 4.20 with bundled LibTomCrypt (`sqlcipher-src` + `-DSQLCIPHER_CRYPTO_LIBTOMCRYPT`):**
   - Uses the `sqlcipher-src 420.0.0` crate already in `Cargo.lock` (which bundles `libtomcrypt 1.18.2` C sources) compiled via `cc` with `-DLTC_NOTHING` and only the 33 minimal `.c` files required for AES, CBC, SHA-1/256/512, HMAC, PBKDF2, and Fortuna.
   - Zero Perl, zero OpenSSL, zero NASM, 100% SQLCipher v4 wire-format compatible.
   - **Disqualifying weaknesses:** LibTomCrypt 1.18.2 (last upstream release 2018) uses software T-table AES without AES-NI (2.4× slower full-DB encryption/backup and classic cache-timing side-channel exposure) and calls legacy Win32 `CryptAcquireContextA`/`CryptGenRandom` (`advapi32.lib`) instead of modern OS entropy APIs.
3. **Option 1c — SQLCipher 4.20 with a custom pure-Rust crypto provider (`sqlcipher-src` + `-DSQLCIPHER_CRYPTO_CUSTOM`):**
   - Compiles the single `sqlcipher.c` amalgamation from `sqlcipher-src 420.0.0` (already in `Cargo.lock`, Sigstore/checksum-verified and ClusterFuzzLite ASan/UBSan/MSan fuzzed upstream) with `-DSQLCIPHER_CRYPTO_CUSTOM=footnote_rust_crypto_setup`, implementing SQLCipher's 17-field `struct sqlcipher_provider` vtable in ~180 LOC of Rust:
     - **HMAC-SHA1/256/512 & PBKDF2-HMAC-SHA1/256/512:** `ring 0.17` (already in `Cargo.lock`).
     - **AES-256-CBC (no padding, per-page):** RustCrypto `aes 0.8` (hardware AES-NI on x86_64, ARMv8 Crypto on AArch64, constant-time `fixslice` software fallback, `zeroize` feature for key-schedule wipe on drop) + `cbc 0.1`. (`ring 0.17` exposes AEAD only, not raw CBC.)
     - **CSPRNG:** `getrandom 0.4` (OS CSPRNG: `ProcessPrng`/`BCryptGenRandom` on Windows, `getrandom(2)` on Linux, `SecRandomCopyBytes` on macOS; already in `Cargo.lock`).
   - Zero Perl, zero OpenSSL, zero NASM, zero LibTomCrypt. 100% SQLCipher v4 wire-format compatible and zero-churn compatible with all existing PRAGMAs (`cipher_version`, `cipher_status`, `cipher_salt`, `sqlcipher_export`).
4. **Option 2 — SQLite3 Multiple Ciphers (`sqlite3mc-src 207.1.0+sqlite3mc-2.7.1-sqlite-3.54.1`):**
   - Single pure-C amalgamation (MIT / CC0-1.0 / Unlicense / Apache-2.0 — all allowlisted in `scripts/third_party.py`), matching SQLite 3.54.1, Sigstore-verified and ASan/UBSan fuzzed upstream.
   - Zero Perl, zero OpenSSL, zero NASM. Auto-detects hardware AES-NI and AVX2/NEON ChaCha20.
   - Default `chacha20` mode provides single-pass RFC 8439 ChaCha20-Poly1305 AEAD (32-byte per-page overhead: 16 B nonce + 16 B Poly1305 tag), built-in `PRAGMA encrypt_temp_db=1`, `PRAGMA memory_security=fill|lock`, native `sqlite3_backup_*` support on encrypted DBs, and optional `PRAGMA cipher='sqlcipher'; PRAGMA legacy=4;` compatibility mode.
   - **Trade-offs vs Option 1c:** Keeps all crypto in custom C code inside the amalgamation (does not move crypto to memory-safe Rust); lacks `PRAGMA cipher_status`, `PRAGMA cipher_version`, and `sqlcipher_export` (requires updating `store.rs`, `lexical.rs`, `semantic.rs`, and `encrypted_store.rs`); changes the on-disk format away from standard SQLCipher v4 if `chacha20` is selected; larger binary delta (+380 KiB vs +278 KiB unless unused ciphers are compiled out); smaller independent enterprise audit pedigree for #25.
5. **Option 3 — Application-layer AEAD (`ring` ChaCha20-Poly1305 / AES-256-GCM over content columns + encrypted Tantivy directory wrapper):**
   - Uses stock `rusqlite/bundled` + `ring 0.17` (`CHACHA20_POLY1305` with 96-bit random nonces and row-bound AAD) encrypting `chunks.heading`, `chunks.text`, and `embeddings.vector` in Rust.
   - **Disqualifying weaknesses:**
     - **Fails threat-model parity:** Leaves the SQLite header, `sqlite_master` schema, row counts, `sources.sha256` (content hashes enable equality/dictionary attacks), `memories` metadata (`scope`, `kind`, `observed_at`, `session`), `memory_tags`, `memory_anchors` (repository file paths and code symbols), record lengths, and WAL/rollback-journal frames in plaintext on disk.
     - **Breaks FTS5 and slows warm reads:** SQLite FTS5 cannot index ciphertext; and because SQLite's page cache holds ciphertext, every row scan must re-decrypt all rows in userspace (+34% slower warm read in benchmarks).
     - **Encrypted Tantivy wrapper is unnecessary:** `crates/search/src/lexical.rs:301-302` already builds Tantivy strictly in RAM (`Index::create_in_ram`) for encrypted databases and writes no `.tantivy` files to disk (`crates/memory/tests/recovery.rs:93,110`). Adding an encrypted on-disk Tantivy directory wrapper increases complexity and metadata leakage (segment counts, file sizes) without improving security for personal-memory scale.

## Threat-Model & Feature Comparison

| Criterion | Baseline (SQLCipher + OpenSSL) | 1a (SQLCipher OS/sys) | 1b (SQLCipher + LibTomCrypt) | **1c (SQLCipher + Rust crypto)** | 2 (SQLite3MC ChaCha20) | 3 (App-layer AEAD) |
|---|---|---|---|---|---|---|
| **SQLite header & `sqlite_master` hidden** | Yes | Yes | Yes | **Yes** | Yes | **No** (plaintext) |
| **WAL & rollback journal encrypted** | Yes | Yes | Yes | **Yes** | Yes | **No** (metadata plaintext) |
| **Tags, code anchors, SHA-256, timestamps hidden** | Yes | Yes | Yes | **Yes** | Yes | **No** (plaintext unless SQL queries broken) |
| **Embeddings encrypted at rest (prevents inversion)** | Yes | Yes | Yes | **Yes** | Yes | Only if blob-encrypted (slower scans) |
| **Temp files protected** | `TEMP_STORE=2` + `PRAGMA temp_store=MEMORY` | Same | Same | **Same** | Same + `PRAGMA encrypt_temp_db=1` | Unencrypted SQLite temp files |
| **Cipher & constant-time / HW accel** | AES-256-CBC + HMAC-SHA512 (AES-NI) | Platform-dependent | Software T-table AES (timing risk, no AES-NI) | **AES-256-CBC + HMAC-SHA512 (AES-NI / `fixslice`)** | ChaCha20-Poly1305 AEAD (AVX2/NEON) | ChaCha20-Poly1305 (`ring`) |
| **Key derivation (32B raw key)** | `x'<64 hex>'` bypasses PBKDF2; HMAC key via 2-iter PBKDF2 | Same | Same | **Same** (`ring::pbkdf2`) | `x'<64 hex>'` or `raw:bin:` bypasses KDF | Direct `ring::aead::UnboundKey` |
| **Key & buffer zeroization** | `Zeroizing` + `sqlcipher_memset` + WER `NOHEAP` | Same | Same | **Same + `aes` `zeroize` feature** | `Zeroizing` + `memory_security=fill\|lock` | `Zeroizing` (SQLite page cache holds ciphertext, Rust holds decrypted Vecs) |
| **#22 (legacy #129) live copy migration** | `copy_encrypted` (`sqlcipher_export`) | Same | Same | **100% unchanged** | Native `sqlite3_backup` (needs `store.rs` update) | Custom row-by-row rewriter |
| **#23 (legacy #130) `footnote-recovery-v1` QR** | Compatible (32B raw key) | Compatible | Compatible | **100% compatible** + external `sqlcipher` CLI recovery | Compatible (32B raw key; needs `sqlite3mc` CLI for external recovery) | Compatible (custom tool required) |
| **Build prerequisites (Win / Linux / macOS)** | C + **Perl** (+ NASM on Win) | Win: **broken** w/o `OPENSSL_DIR`; Linux: `libssl-dev` | C compiler only | **C compiler + Rust only** | **C compiler only** | C compiler + Rust only |
| **License (`scripts/third_party.py`)** | Allowed | Allowed | Allowed (includes WTFPL) | **All `MIT OR Apache-2.0` + existing `sqlcipher-src`** | Allowed (`MIT/CC0/Unlicense/Apache-2.0`) | Already in tree |
| **#25 (legacy #134) audit surface** | Huge (~500k LOC OpenSSL C/ASM) | 3 OS crypto stacks | Unmaintained 2018 C crypto | **SQLCipher 4.20 codec + ~180 LOC Rust bridge over `ring` + `aes`/`cbc`** | Pure-C amalgamation with custom C crypto | Rejected on threat model |

## Prototype Benchmarks & Interoperability

All six configurations were compiled and measured on the reference machine (**Intel Core Ultra 7 270K Plus, 24 logical CPUs, 47.6 GiB RAM, Windows 11, Rust 1.100.0, MSVC 14.52**) using Footnote's exact release profile (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`) in an isolated temporary harness outside the repository. All Perl-free candidates were built with Strawberry Perl and NASM explicitly stripped from `PATH`.

### Workload

Exact Footnote Memory schema (`sources`, `chunks`, `search_fts` FTS5, `memories`, `embeddings` with 384-byte `i8` vectors, `memory_tags`, `memory_anchors`, `PRAGMA journal_mode=WAL`, `PRAGMA temp_store=MEMORY`), seeded with `N = 500` memories (~250-char text + 384 B vector + tag + code anchor), measuring:

- **Clean build:** isolated `CARGO_TARGET_DIR` release build (`cc` static C lib compile + `cargo build --release`).
- **Exe delta:** stripped `.exe` size minus `plain-sqlite` (`1,322,496 B`).
- **Open (cold):** 3 warmup + 20 timed `open` + raw 32-byte key + `SELECT count(*) FROM chunks`.
- **Read scan + FTS5 (warm):** 10 warmup + 100 timed full scans of 500 chunks + 500 embeddings + FTS5 BM25 query (`app-aead` omits FTS5 since ciphertext cannot be indexed).
- **Single write:** 5 warmup + 50 timed single-memory WAL transactions.
- **Full backup:** 2 warmup + 10 timed encrypted snapshots (`sqlcipher_export` for SQLCipher backends; `sqlite3_backup` for plain/SQLite3MC/app-aead).

### Measured Results

| Backend | Perl-free? | Clean Build (s) | Exe Size (B) | Delta vs Plain | Plaintext Leak? | Bulk 500 (ms) | Open p50 / p95 (ms) | Read+FTS p50 / p95 (ms) | Write 1 p50 / p95 (ms) | Backup p50 / p95 (ms) |
|---|---|---:|---:|---:|---|---:|---:|---:|---:|---:|
| `plain-sqlite` (unencrypted ref) | Yes | 3.62 | 1,322,496 | — | Header + Schema + Text | 230.99 | 0.550 / 0.647 | 0.296 / 0.360 | 5.313 / 10.495 | 21.337 / 30.851 |
| `sqlcipher-openssl` (current baseline) | **No** (Perl+NASM) | **415.86** | **5,761,536** | **+4,439,040 (+4.23 MiB)** | None | 164.04 | 0.692 / 0.805 | 0.301 / 0.323 | 7.452 / 10.158 | 38.735 / 54.723 |
| `sqlcipher-ltc` (Opt 1b) | Yes | 11.16 (6.82 C + 4.34 Rust) | 1,604,096 | +281,600 (+275 KiB) | None | 176.67 | 1.400 / 3.614 | 0.297 / 0.361 | 5.036 / 10.390 | 53.675 / 64.685 |
| **`sqlcipher-rust` (Opt 1c, chosen)** | **Yes** | **12.41** (4.60 C + 7.81 Rust) | **1,607,168** | **+284,672 (+278 KiB)** | **None** | **195.67** | **0.958 / 3.368** | **0.295 / 0.392** | **3.131 / 7.752** | **22.150 / 37.248** |
| `sqlite3mc` (`chacha20`, Opt 2) | Yes | 10.31 (6.32 C + 3.99 Rust) | 1,711,616 | +389,120 (+380 KiB) | None | 67.29 | 0.617 / 0.666 | 0.296 / 0.339 | 2.887 / 3.386 | 18.433 / 23.405 |
| `sqlite3mc` (`sqlcipher` v4, Opt 2) | Yes | 10.31 (same binary) | 1,711,616 | +389,120 (+380 KiB) | None | 69.31 | 0.853 / 0.889 | 0.288 / 0.294 | 3.215 / 5.714 | 21.152 / 22.014 |
| `app-aead-ring-chacha20` (Opt 3) | Yes | 4.77 | 1,386,496 | +64,000 (+62.5 KiB) | **Header + Schema + Metadata** | 69.73 | 0.502 / 0.549 | 0.398 / 0.436 *(no FTS5)* | 2.842 / 3.523 | 17.625 / 22.228 |

*Workspace build impact (full `footnote` repo, clean `CARGO_TARGET_DIR`):* `cargo check --locked` = **39.21 s** vs `cargo check --locked --features encryption` (vendored OpenSSL) = **536.56 s (+497.35 s, 13.7×)**.

### Cross-Format Interoperability Proof

All four SQLCipher v4-capable backends were cross-verified bidirectionally (6/6 checks passed) using the same 32-byte raw key (`x'5a5a...5a'`, 555 rows):

- `sqlcipher-rust` (`footnote-rust-crypto`, SQLCipher `4.20.0 community`) opened databases created by `sqlcipher-openssl`, `sqlcipher-ltc`, and `sqlite3mc (sqlcipher v4)`.
- `sqlcipher-openssl` (`openssl`, SQLCipher `4.20.0 community`) opened databases created by `sqlcipher-rust`, `sqlcipher-ltc`, and `sqlite3mc (sqlcipher v4)`.
- `sqlite3mc (sqlcipher v4)` and `sqlcipher-ltc` (`libtomcrypt`) opened databases created by `sqlcipher-openssl` and `sqlcipher-rust`.

## Decision

**Adopt Option 1c: SQLCipher 4.20 (`sqlcipher-src`) backed by a custom pure-Rust cryptographic provider (`SQLCIPHER_CRYPTO_CUSTOM` using `ring 0.17` + RustCrypto `aes 0.8` with `zeroize` + `cbc 0.1` + `getrandom 0.4`).**

Why Option 1c wins over the other Perl-free candidates:

1. **Zero format break & full external recovery:** Preserves the exact SQLCipher v4 on-disk format already audited in `docs/security/AUDIT-2026-11-18.md`, keeps 100% of `crates/search/src/store.rs`, `lexical.rs`, `semantic.rs`, and all existing encryption tests unchanged, and allows independent emergency recovery with standard `sqlcipher` tooling using the `footnote-recovery-v1` key.
2. **Eliminates OpenSSL + Perl + NASM completely:** Cuts standalone clean release build time from **415.86 s to 12.41 s (33.5× faster)** (and removes the +497.35 s workspace `cargo check` OpenSSL penalty), eliminates ~500k LOC of C/assembly OpenSSL from the CVE surface, shrinks the encryption binary delta from **+4.23 MiB to +278 KiB (−93.6%, −3.96 MiB / −4,154,368 B)**, and compiles identically on Windows, Linux, and macOS with only Rust + a C compiler.
3. **Hardware-accelerated, memory-safe cryptography & faster writes/backups:** Uses `ring 0.17` (already in `Cargo.lock`) for HMAC/PBKDF2, RustCrypto `aes 0.8` (`zeroize` + AES-NI / ARMv8 Crypto / constant-time `fixslice` fallback) + `cbc 0.1` for page ciphering, and `getrandom 0.4` for OS entropy. Avoiding OpenSSL 3's per-page `EVP_MAC_fetch` lookup (`sqlcipher.c:115626`) makes full encrypted backups **1.75× faster** (`22.15 ms` vs `38.74 ms` p50) and single-memory WAL commits **2.38× faster** (`3.13 ms` vs `7.45 ms` p50) than the current OpenSSL baseline, while avoiding LibTomCrypt's slow/non-constant-time software T-table AES (`53.68 ms` backup p50).
4. **Clean fallback path:** Keep **Option 2 (`sqlite3mc-src`, `chacha20` AEAD)** documented as the vetted fallback if #25 (independent security review) prefers a single pure-C amalgamation with native AEAD and `sqlite3_backup` over reviewing the ~180-LOC Rust `sqlcipher_provider` FFI bridge, or if upstream `libsqlite3-sys` ships `bundled-sqlite3mc` first.

## Cargo / `libsqlite3-sys` Integration Constraint

Inspecting `libsqlite3-sys-0.40.0/build.rs:86-272` reveals one important build-graph constraint that the follow-up implementation PR must address cleanly:

- `Cargo.toml:21` enables `rusqlite = { version = "0.43", features = ["bundled", "backup"] }` workspace-wide. Because Cargo features are additive, `--features encryption` cannot disable `bundled`; instead, `libsqlite3-sys` overrides `bundled` only when `bundled-sqlcipher` or `sqlcipher` is active.
- Currently `libsqlite3-sys 0.40.0` exposes `bundled-sqlcipher` (which panics on Windows without `OPENSSL_DIR` and links system `libcrypto` on Linux) and `bundled-sqlcipher-vendored-openssl`, but **no** `bundled-sqlcipher-custom` (or `bundled-sqlite3mc`) feature.
- **Recommended integration path (two stages):**
  1. **Immediate (implementation PR, before #22 / legacy #129):** Add a small workspace crate `crates/sqlcipher-rust` implementing `footnote_rust_crypto_setup` (`sqlcipher_provider` vtable) over `ring` + `aes` (`features = ["zeroize"]`) + `cbc` + `getrandom`, and upstream a minimal `bundled-sqlcipher-custom` feature PR to `rusqlite/libsqlite3-sys` (roughly 20 lines in `libsqlite3-sys/build.rs`: compile `sqlcipher-src` with `-DSQLCIPHER_CRYPTO_CUSTOM=<symbol>` and skip OpenSSL linkage). If upstream merge lags #22, wire `libsqlite3-sys` via a clean workspace `[patch.crates-io]` shim on `libsqlite3-sys` gated strictly to `--features encryption` (keeping `scripts/third_party.py --check` green and `Cargo.lock` deterministic).
  2. **Post-upstream:** Drop any workspace patch once `libsqlite3-sys` ships `bundled-sqlcipher-custom`, enabling `--features encryption` across Windows, Linux, and macOS in `.github/workflows/ci.yml` and evaluating inclusion in `dist-workspace.toml` release binaries.

## Consequences & Follow-Up Plan

| Step | Issue Alignment | Action |
|---|---|---|
| 1. Implement Rust `sqlcipher_provider` & swap backend | New follow-up issue under Epic #8 (prerequisite to #22) | Implement `crates/sqlcipher-rust` (`ring` + `aes` with `zeroize` + `cbc` + `getrandom`), drop `rusqlite/bundled-sqlcipher-vendored-openssl` / `openssl-src`, enable `--features encryption` CI checks on both `windows-latest` and `ubuntu-latest` (and macOS when added), and add cross-vector KAT tests verifying byte-exact SQLCipher v4 compatibility. |
| 2. Live migration on a copy with rollback | #22 (legacy #129) | Proceeds unchanged on top of `copy_encrypted` (`sqlcipher_export`) and SQLCipher v4 format — zero format migration needed if any test stores already exist. |
| 3. Recovery QR & cross-computer restore | #23 (legacy #130) | Proceeds unchanged on `footnote-recovery-v1` (32-byte raw key); now testable across Windows, Linux, and macOS builds without Perl/OpenSSL setup. |
| 4. macOS & Linux key stores | #24 (legacy #133) | Unblocked from OpenSSL/Perl build friction on Linux/macOS runners; implements `trait Keys` for Keychain and Secret Service. |
| 5. Independent security review | #25 (legacy #134) | Scope focuses on `crates/sqlcipher-rust`'s ~180-LOC `extern "C"` `sqlcipher_provider` FFI bridge (pointer bounds, no panic across FFI, constant-time/zeroized buffers, error propagation) plus `store.rs`, `personal_store.rs`, and OS key stores — instead of auditing a vendored OpenSSL 3.6.3 build. |
