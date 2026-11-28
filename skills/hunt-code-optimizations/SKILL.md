---
name: hunt-code-optimizations
description: "Use when auditing Rust, TypeScript/React, or Python crates across multiple deep passes for algorithmic speedups, arXiv research transfer, better dependencies, zero-cost robustness, and code simplification. Runs scan_hotspots.py and audit_deps.py to map hot loops, allocations, and crate bloat."
license: MIT
---

# Hunt code optimizations

Multi-pass, evidence-backed optimization audit. Never modify tracked repo files; emit verifiable candidates only.

## Run
```bash
python skills/hunt-code-optimizations/scripts/scan_hotspots.py --root . --out scratch/scan.md
python skills/hunt-code-optimizations/scripts/audit_deps.py --root . --out scratch/deps-audit.md
python -m unittest discover -s skills/hunt-code-optimizations/scripts -p "test_*.py" -v
```
Read [references/known-ledger.md](references/known-ledger.md) first; skip any item already shipped, rejected, or open in `#254`–`#267`.

## Lenses & Rules
| Id | Lens | Target |
|---|---|---|
| O1 | Hotspots | Unhoisted `Regex::new`, dynamic `IN`/`prepare`, loop `tx.execute`/`canonicalize`, `env::var` |
| O2 | Layout | `size_of`, nested `Vec<Vec<_>>`, `String` keys vs interned IDs, `Cow`, `NonZeroU*` |
| O3 | Storage/IPC | SQLite indexes/`WITHOUT ROWID`/`PRAGMA`s, Tantivy collectors/merges, mutex-across-I/O |
| O4 | Algorithms | Apply [references/research-radar.md](references/research-radar.md): SIMD, sketches, CSR, early exit |
| O5 | Dependencies | Permissive crates only; eliminate dups, proc-macros, feature bloat, redundant parsers |
| O6 | Robustness | Zero-cost invariants: UTF-8 slice safety, checked casts, no silent `let _ =` drops |
| O7 | Simplification | Deduplicate cross-file helpers, shrink monster functions, unify boundary traits |
| O8 | Cross-Crate | Trace end-to-end journeys; kill `Value` ping-pong, duplicate hashes, unbatched IPC |

Detailed pass order and contrarian prompts: [references/pass-playbook.md](references/pass-playbook.md). Pass history: [references/pass-log.md](references/pass-log.md).

## Evidence Format (Required per Finding)
- `ID` + `Title` + `Crate` + `Category` (`perf|algo|arxiv|dep|robustness|simplify`)
- Exact `file:line-range` verified on disk (never guess lines)
- Mechanism: concrete Big-O, allocations, syscalls, bytes, or invariant bug
- Impact / Effort (`high|med|low`) + Risk & determinism/security check
- Gate: required proof (`M1`, `L1`, `MEM-31`, `C1`, `bench-gate`, `third_party.py --check`)
