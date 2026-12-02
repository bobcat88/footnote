# ADR 0015: Scripted-Chain Calling Benchmark Decision (`chain-footnote-calls` and `#375`)

Rejected 2 December 2026 (`do not adopt B`; `#375` closed as not planned). Issues `#369`, `#371`, `#373`, `#374`, `#375`.

---

## Context & Pre-Registered Rule

Epic `#369` tested whether loading the read-only [`chain-footnote-calls`](../../skills/chain-footnote-calls/SKILL.md) skill (`#371`) reduces live multi-step code-graph lookup cost compared to unprompted tool use, and whether a dedicated sandboxed MCP scripting tool (`#375`) is worth building for shell-less clients.

**Fixed decision rule (`#374`, written before the run):**
Adopt the skill or build the `#375` scripted-lookup MCP tool **only** if Arm B lowers **cost per accepted task**, with a paired 95% bootstrap CI strictly below zero (`hi < 0`), **and** acceptance does not drop. Otherwise, do not adopt or build `#375`.

## Spend Approval & Harness Method

- **Maintainer approval (2026-12-02):** Approved `claude-haiku-5-5` with a `$1.00` total spend cap (`$0.25` per-call cap, `$0.1163–$0.2762` pre-run estimate) and provider fallback permission (`gpt-6-luna` / `gemini-4-hydrogen` low if Haiku failed). All `42` live calls succeeded on `claude-haiku-5-5` with `0` provider or runner errors and **`$0.109122` actual spend**.
- **Harness & fixture isolation (`#373`):** Multi-turn [`run_arms.py`](../../scripts/code_mode_bench/run_arms.py) over the 7-task [`tasks.json`](../../scripts/code_mode_bench/tasks.json) suite (`C0_control` + 6 multi-hop chain tasks `C1`–`C6`, `3` runs × `2` arms = `42` calls) using `Bash` + isolated `footnote --db ... mcp` against per-run copied and `footnote code-index`-built temporary fixtures (`FOOTNOTE_STATE_DIR` and `FOOTNOTE_POLICY_FILE` isolated per run, `FOOTNOTE_CODE_PARSER=1`, `--setting-sources ""`, `--strict-mcp-config`, `--no-session-persistence`, `--output-format stream-json --verbose`, `seed = 20261111`, `5,000` paired bootstrap resamples following [`LEAN-B-BENCHMARK.md`](../LEAN-B-BENCHMARK.md)).
- **Command run:**
  ```powershell
  FOOTNOTE_BENCH_APPROVED=1 FOOTNOTE_BIN="$HOME\AppData\Local\Programs\footnote\footnote.exe" `
    python -I scripts/code_mode_bench/run_arms.py --fixture <fixture-dir> --runs 3 --arms A,B --model claude-haiku-5-5 --max-usd-per-run 0.25 --out <results.json>
  ```

---

## Results (`claude-haiku-5-5`, 2026-12-02)

### 1. Summary across all 7 tasks (`21` paired runs per arm, `42` calls, `0` errors)

| Arm | Accepted | Cost total (`$`) | Cost / accepted (`$`) | Med cost (`$`) | Med turns | Med tool calls | Med cache-read | Med cache-write | Med output | Med wall (`s`) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **A** (Control, no skill) | `17/21` (`81.0%`) | `0.051640` | **`0.003038`** | `0.002625` | `6` | `5` | `30,633` | `6,509` | `1,644` | `10.109` |
| **B** (`chain-footnote-calls` appended) | `18/21` (`85.7%`) | `0.057482` | **`0.003193`** | `0.002805` | `6` | `5` | `23,741` | `7,434` | `1,748` | `9.703` |

- **Paired bootstrap (`B - A`, cost per accepted task):** point **`+$0.000156`**, 95% CI **`[-$0.000527, +$0.000567]`** (`5,000` valid resamples).

### 2. Multi-hop chain slice only (`C1`–`C6`, `18` paired runs per arm) and control (`C0_control`, `3` pairs)

| Slice | Arm A Acc | Arm A Cost/Acc (`$`) | Arm A Med turns / tools / cache-rd | Arm B Acc | Arm B Cost/Acc (`$`) | Arm B Med turns / tools / cache-rd | Paired bootstrap `B - A` (95% CI) |
|---|---|---:|---|---:|---:|---|---|
| **Chain tasks (`C1`–`C6`)** | `14/18` (`77.8%`) | `0.003414` | `6 / 5 / 30,794.5` | `15/18` (`83.3%`) | `0.003543` | `6 / 5 / 33,393.0` | `+$0.000129` `[-$0.000790, +$0.000626]` |
| **Control (`C0_control`)** | `3/3` (`100%`) | `0.001280` | `2 / 1 / 12,412` | `3/3` (`100%`) | `0.001445` | `2 / 1 / 13,297` | `+0.000165` (`+885` cache-rd / `+867` write) |

### 3. Per-task breakdown (`3` runs per arm)

| Task | Arm A Acc | Arm A Total (`$`) | Arm A Med turns / tools / out | Arm B Acc | Arm B Total (`$`) | Arm B Med turns / tools / out |
|---|---:|---:|---|---:|---:|---|
| `C0_control` | `3/3` | `0.003841` | `2 / 1 / 287` | `3/3` | `0.004335` | `2 / 1 / 278` |
| `C1_round_cents_upstream` | `2/3` | `0.009558` | `7 / 6 / 2,243` | `3/3` | `0.009240` | `6 / 5 / 2,358` |
| `C2_normalize_code_upstream` | `3/3` | `0.006084` | `3 / 2 / 1,263` | `3/3` | `0.009041` | `7 / 6 / 1,910` |
| `C3_handle_webhook_callees_upstream` | `0/3` | `0.008083` | `6 / 5 / 1,774` | `0/3` | `0.008904` | `6 / 5 / 1,633` |
| `C4_reserve_charge_upstream` | `3/3` | `0.007017` | `5 / 4 / 1,379` | `3/3` | `0.008011` | `5 / 4 / 1,676` |
| `C5_build_invoice_downward` | `3/3` | `0.008529` | `7 / 6 / 1,923` | `3/3` | `0.009830` | `7 / 6 / 2,122` |
| `C6_dispatch_incoming_downward` | `3/3` | `0.008527` | `8 / 7 / 1,591` | `3/3` | `0.008121` | `6 / 5 / 1,715` |

**Observations:**
1. Appending the `2,412`-char skill increased per-call cache creation (`6,509` → `7,434` median cache-write tokens) without reducing median turns (`6` vs `6`) or tool calls (`5` vs `5`) across the suite; on `C2`, Arm A completed the chain in `3` turns / `2` tool calls (`$0.006084`) vs `7` turns / `6` calls (`$0.009041`) for Arm B.
2. `C3_handle_webhook_callees_upstream` scored `0/3` in both arms for the same prompt wording reason (`"not the edges out of handleWebhook itself"` caused both arms to exclude `handleWebhook` calling `verifySignature:395` and `formatCurrency:398` when reporting the caller level). Both arms were treated identically, and removing `C0` leaves the decision unchanged (`[−$0.000790, +$0.000626]`).

---

## Decision

1. **Do not adopt `chain-footnote-calls` as always-on / default prompt guidance.** Under the pre-registered decision rule, Arm B neither lowered cost per accepted task (`+$0.000156`, 95% CI `[-$0.000527, +$0.000567]`) nor cleared `hi < 0`. Keep [`skills/chain-footnote-calls/SKILL.md`](../../skills/chain-footnote-calls/SKILL.md) purely optional (never injected by default).
2. **Do not build `#375` (`feat(mcp): read-only scripted lookup tool`).** Because shell-based chaining failed to lower cost per accepted task even with unrestricted Bash available, embedding a sandboxed scripting interpreter in `src/mcp.rs` (plus ~500 B tool-budget consumption and sandbox maintenance) is not justified. Close `#375` as not planned, citing this ADR.
3. **Summary row added to [`BENCHMARKS.md`](../../BENCHMARKS.md) (`CODE-MODE`, Grade `C`).**
