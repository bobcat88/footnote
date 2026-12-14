# ADR 0016: Encode the recovery QR with an in-repo encoder whose buffers are wiped

Accepted 14 December 2026. Issue #318.

## Context

`recovery::qr` turned the recovery text (`footnote-recovery-v1:<64 hex>:<16 hex>`, 102 bytes) into a QR matrix with `qrcode 0.15.0`. The returned matrix is `Zeroizing`, but the encoder's own state is not: its bit stream, data and Reed-Solomon codewords, and its colour matrix all hold the key, and the crate has no `zeroize` support (no reference to it in its 0.15.0 source). The best the old code could do was overwrite the one matrix it could reach, with a `shortcut:` comment admitting that the bit stream and codewords stayed out of reach. A key that is wiped everywhere else (`Zeroizing<[u8; 32]>`, the keystore blobs) was left in freed heap by the one function that draws it.

## Options

| Option | Result |
|---|---|
| Upstream `zeroize` in `qrcode` | Needs a feature and `Zeroize` impls on its private buffers, merged and released upstream. Not available today and not ours to schedule. |
| Another maintained QR crate | Each would be a new dependency: `docs/DEFINITION-OF-DONE.md` item 4 requires a security review of its code and build, and none is known to wipe its buffers either. Nothing in the lockfile or registry cache offers it. |
| Patch or fork `qrcode` | Moves the same code into our tree with the maintenance cost of a general encoder, to wipe buffers that only one payload size ever uses. |
| **In-repo encoder for the fixed payload** | One size (version 6, level M, byte mode, 41×41), about 340 lines of code plus tests, no new dependency. Every key-derived buffer sits in one struct that zeroizes itself on drop. |

## Decision

`crates/memory/src/recovery_qr.rs` encodes exactly the 102-byte recovery payload as a version 6, level M, byte-mode symbol. Any other length is an error, so the encoder cannot silently grow into a general one. The recovery key format and the QR payload are unchanged; only the module placement and mask can differ from the old crate's output, and any mask is a valid QR code.

- All secret state (`data`, Reed-Solomon `ec`, interleaved `words`, and the `base`, `trial` and `best` matrices) lives in a `Scratch` struct. `Drop` calls `wipe()`, which destructures every field, so adding a buffer without wiping it does not compile.
- Buffers are fixed-size arrays, so nothing reallocates and leaves a stale copy. `Scratch` is built zeroed and not moved after secrets enter it.
- The result is copied once into the `Zeroizing<Vec<u8>>` the caller already received.
- The `qrcode` dependency and its `THIRD-PARTY-NOTICES.md` line are removed, so the change drops a dependency instead of adding one.

## Consequences

- Tests decode the symbol with `quircs` under all eight masks, for fixed and random keys, and check that `wipe()` clears every buffer and that `Scratch` has drop glue.
- Not covered: single bytes the compiler keeps in registers or spills to the stack, and timing. The arithmetic is not constant time. Both existed before and are outside #318.
- If the recovery text length ever changes, `payload_length_matches_the_recovery_format` fails and the symbol version must be revisited.
- A UI that renders the matrix (not built yet) still has to protect the image it draws.
