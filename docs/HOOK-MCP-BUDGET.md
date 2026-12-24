# Unified Hook + MCP Budget & Shared Shown-Log (`#60`, `#242`)

Design, quantitative thresholds, security invariants, and replay measurements for Footnote's unified per-turn injection budget and cross-channel `"already shown"` log across hooks and MCP.

---

## 1. Problem & Measured Baseline (`#60`, `#509`, `#242`)

Before `#60`, every Footnote hook channel injected into the agent context under an independent silo, and hooks only shared delivery state with MCP when a host wrapper explicitly passed `FOOTNOTE_CONTEXT_SESSION_FILE` (Codex only):

- **Measured 154k-token real session (`#60` / `#509`):**
  - Prompt recall injected 4 memories per prompt (`memory.recall_limit = 4`); roughly half (`~50%`) were off-topic noise.
  - `SessionStart` with legacy full packs injected 10 global preferences regardless of task relevance, and stacked `startup_pack` + `branch_cue` + `VISIBLE` + `REVIEW` + `SKILLS_REVIEW` + `KEYWORD_ONLY` + `LEAN_B_RULES` with no shared ceiling (exceeding 6,200 bytes / ~1,560 tokens on turn 0).
  - Prompt turns stacked `branch_cue` (up to 900 chars) + `recalled` (~1,150 chars) + `skills` (~560 chars) + `idle_note` (~150 chars) with no single cap.
  - Claude Code, Antigravity (`agy`), and daemon-proxied `footnote mcp` sessions had no shared shown-log, causing MCP `footnote_recall` and `footnote_get` to repeat memories the hook had already injected in full (and hooks to re-inject memories fetched via MCP).
- **Calibrated retrieval operating points in the codebase (`BENCHMARKS.md`):**
  - `MEM-31` / `#398` / `#402` (150-query FR/EN eval, `MEM-37` calibration): on the shipped MIT pair (`bekko-a8m + gte-small`, `dense_cosine` kept unweighted across models), `top1_cosine` AUROC = `0.9292`, and `cos >= 0.65` yields `86.7%` negative abstention (`13.3%` FTR) and `0.8833` `any@5`. On opt-in `jina-v5-nano`, `top1_cosine` AUROC = `0.9581`, and calibrated `cos >= 0.48` yields `80.0%` abstention (`20.0%` FTR), `0.9250` `any@5`, and `0.8000` FR->EN `any@5` (vs `0.6250` `any@5` if over-pruned at `0.65`). Opt-in preset (`ADR 0006`, `#402`): set `"cos_floor": "auto"` in `<state>/memory.json` (`default: null`, `0.00 ms` latency, `0 B` RAM) to select `0.65` for the MIT pair, `0.48` for `jina-v5-nano`, or `null` (fail safe) for uncalibrated custom models.
  - `LEAN-18` (100-skill routing, `#402` model-aware gate): `bekko-a8m + gte-small` uses `dense_cosine >= 0.65` (`94.4%` precision, `2.8%` wrong, `0.0%` plain-prompt false triggers); opt-in `jina-v5-nano` uses calibrated `dense_cosine >= 0.52` (`94.4%` right, `2.8%` wrong, `0.0%` plain-prompt false triggers on 60 held-out prompts).
  - `MEM-28` (`#513` compact startup): compact startup averages `810` bytes (`~203` tokens); tool-moment hooks inject `195–295` bytes (`~49–74` tokens).
  - `#456` / `#242` cache economics: prompt-cache reads represent `~87%` of session cost, and one extra model round trip re-reads `~1×` session context.

---

## 2. One Shared Per-Turn Budget Allocator (`src/hook.rs`)

All hook injections (`SessionStart`, `UserPromptSubmit`, `PreInvocation`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`) pass through `TurnAllocator` enforcing hard UTF-8 byte ceilings (inclusive of headers, section separators, and `footnote_get` footers; `estimated_tokens = bytes.div_ceil(4)`). Prompt and eligible tool events belonging to the same host turn share one cumulative ceiling (`1,200 B` / `300` est. tokens by default, or `turn_budget_chars`), while `SessionStart` keeps its own startup budget and resets turn tracking (`PostToolUse` branch cues also stay within their `900 B` section cap inside the remaining turn allowance):

| Event | Default budget (UTF-8 bytes) | Est. tokens (`bytes / 4`) | Override (`memory.json`) |
|---|---:|---:|---|
| `SessionStart` (normal) | `3,400 B` | `850 tok` | `turn_budget_chars` (`128..=32768`) |
| `SessionStart` (`binding` subagent) | `900 B` | `225 tok` | `turn_budget_chars` |
| Host turn (`UserPromptSubmit` / `PreInvocation` + `PreToolUse` / `PostToolUse` / `PostToolUseFailure` sum) | `1,200 B` | `300 tok` | `turn_budget_chars` (or `recall_max_chars + 180` when `pointer_packing: true`) |

### Unified Score Competition & Cache-Stable Rendering

Candidates across every section carry a normalized priority/relevance score in `[0.0, 1.0]` and compete greedily for the single turn budget:

| Candidate source | Score range | Notes |
|---|---|---|
| Startup handoff (`handoff`) | `0.98` | Highest priority; only consumed in DB if actually selected |
| Startup binding rules (`binding`) | `0.96` (`-0.002/rank`) | Standing user/project rules |
| `KEYWORD_ONLY` diagnostic notice | `0.94` | Alerts when configured GGUF model cannot load |
| `IdleNotice` (cache expiry) | `0.93` | Prompts clean handoff before cold cache writes |
| Startup `project-context` / locked | `0.92` (`-0.002/rank`) | Explicitly curated project context |
| `VISIBLE` citation cue | `0.91` | Automatically pruned if zero memories fit |
| Branch cue (`locked` / `decision` / `fix` / `fact`) | `0.90` / `0.87` / `0.83` / `0.76` | Competes directly against startup pack & recall |
| Prompt recall & tool-moment memories | `recall_relevance_prob(m, rank)` | Anchors `0.90–0.95`, hybrid cosine calibrated, lexical rank prior |
| `REVIEW` / `SKILLS_REVIEW` notices | `0.89` / `0.88` | Pending review queue notices |
| `LEAN_B_RULES` (opt-in) | `0.86` | Competes in the same `SessionStart` budget |
| `PreToolUse` edit impact / file dependents (`CodeDependents`) | `0.85` (`-0.01/rank`) | One line per edited definition (at most 3, highest radius first; `#417`, rule in `docs/CODE-GRAPH-DESIGN.md` section 14), each shown once per session unless its summary changed; the file-level dependents line only when the edit maps to no definition |
| Suggested skills (`memory.skills`) | `0.84` / `0.78` | Individual skills compete fairly against recall hits |
| Workspace capabilities (`WorkspaceCapabilities`) | `0.74` | Single bounded line (`<= 260 B`) naming local Code Graph and ready cached Library docs; omitted when absent or in `binding` subagent mode |
| Legacy `startup_pack: "full"` unpinned items | `0.74` (`-0.01/rank`) | Yields to higher-value decisions, notices, and rules |

**Invariants:**
1. **Exact byte verification:** Each candidate is tested against the exact rendered UTF-8 byte length (including `framed()` titles, `\n\n` joins, and `footnote_get id=[...]` footers). Total output never exceeds `budget_bytes`.
2. **No rank inversion:** Inside ranked memory lists (`BranchCue`, `RecalledMemories`, `ToolMemories`), once a higher-ranked item cannot fit even as a 60-char pointer, lower-ranked shorter items in that section do not jump ahead of it.
3. **Cache-stable prefix order (`#242`):** Regardless of competition order, selected items always render in a fixed deterministic section order (`StartupPack` → `BranchCue` → `RecalledMemories` → `ToolMemories` → `CodeDependents` → `Skills` → `VisibilityNote` → `WorkspaceCapabilities` → notices → `LeanRules`), sorted by intra-section rank with zero timestamps or filesystem-order randomness.
4. **No phantom `st.shown` / `st.skills_shown`:** Only memories and skills that actually won budget space are recorded in `st.shown`, `st.delivery`, `st.skills_shown`, `watch_skills`, and `activity.jsonl`.

### Cross-Event Host-Turn Accounting, Fallback & Isolation (`#164`, `#165`)

- **Explicit host turn ID + privacy:** When a host provides `turn_id` or `turnId` (such as Codex `turn_id`), `Event::normalize` hashes it to a 16-hex SHA-256 prefix (`turn_key`) so raw turn identifiers or prompt text never reach `<session>.json`. Switching to a new `turn_key` resets `turn_emitted_bytes` to `0` and restores the full turn allowance.
- **Deterministic fallback:** For hosts without a reliable turn identifier, `Session` tracks `turn_emitted_bytes` across prompt (`UserPromptSubmit` / `PreInvocation`) and eligible tool (`PreToolUse`, `PostToolUse`, `PostToolUseFailure`) events, resetting on a new `UserPromptSubmit`, on `PreInvocation` when `turn_prompt_hash` changes, on non-`stop_active` turn-ending `Stop`, or on `SessionStart`. Same-turn `PreInvocation` steps preserve `turn_emitted_bytes` without double-counting.
- **Lock-safe atomic accumulation & no phantom tracking:** `SharedDeliverySync::allocate_and_commit` holds `<session>.lock` exclusively while reading disk turn state, computing remaining `budget = turn_ceiling.saturating_sub(already_emitted)`, allocating inside the remaining allowance, and persisting updated `turn_emitted_bytes` together with `st.shown`, `st.docs_shown`, and `st.delivery`. Monotonic `turn_epoch` and `reset_epoch` reject stale concurrent writers so pre-reset hooks never resurrect cleared turn bytes or entries, and exhausted events (`effective_budget == 0` or empty allocation) log `"budget_full"` with zero phantom tracking.
- **Session isolation:** Each session owns its own `<session>.json` and `<session>.lock`; independent sessions never share or drain another session's host-turn budget.

---

## 3. Quantitative Push-or-Pull Rule (`#60` / `#509`)

For every recalled memory candidate on prompt turns, `PushOrPullContext::decide` compares the expected cost of **pulling** on demand against the cumulative re-read cost of **pushing** full text into the cached context:

$$\text{push full iff}\quad p_{\text{need}} \ge p_{\text{push\_min}} \quad\land\quad p_{\text{need}} \cdot C_{\text{rt}} > \Delta S \cdot N_{\text{left}}$$

where:

- $p_{\text{need}} \in [0, 1]$ is the calibrated relevance probability (`recall_relevance_prob`):
  - Exact file/symbol/issue anchor or error-signature match: $0.90\text{–}0.95$ (`-0.04` per rank).
  - Hybrid `dense_cosine` available (calibrated from `MEM-31` & `LEAN-18`):
    $$p_{\text{need}} = \text{clamp}\!\left(\frac{\cos - 0.37}{0.40} + b_{\text{locked/decision}} - 0.03 \cdot \text{rank},\; 0,\; 0.96\right)$$
    so $\cos = 0.75 \mapsto 0.95$, $\cos = 0.65 \mapsto 0.70$, $\cos = 0.60 \mapsto 0.575$, $\cos = 0.50 \mapsto 0.325$, $\cos \le 0.44 \mapsto < 0.20$.
  - Lexical-only fallback: rank 0 → `0.76`, rank 1 → `0.64`, rank 2 → `0.44`, rank 3+ → `0.34` (`+0.08` locked/decision, `+0.04` fix).
- $\Delta S = \lceil \text{full\_bytes} / 4 \rceil - \lceil \text{pointer\_bytes} / 4 \rceil$ is the extra token size of pushing the 200-char snippet instead of a 60-char one-line pointer (`~35` tokens for a typical 200-char snippet).
- $C_{\text{rt}} = \text{clamp}(0.25 \cdot C_{\text{ctx}},\; 1{,}500,\; 40{,}000)$ is the amortized round-trip re-read cost in tokens ($C_{\text{ctx}}$ read from the session transcript tail when available, defaulting deterministically to `12,000` tokens; the `0.25` factor accounts for batched tool calls within a turn; prompt-cache read discounts cancel on both sides of the inequality).
- $N_{\text{left}} = \max(10,\; 40 - 2 \cdot \text{turns})$ is the deterministic remaining-calls horizon.
- $p_{\text{push\_min}} = 0.45$ (minimum confidence to spend full-snippet tokens) and $p_{\text{floor}} = 0.20$ (omit completely below floor).

### Decision Bands & Worked Examples

| Scenario | $p_{\text{need}}$ | $C_{\text{ctx}}$ / $C_{\text{rt}}$ | $N_{\text{left}}$ | $\Delta S$ | $p \cdot C_{\text{rt}}$ vs $\Delta S \cdot N_{\text{left}}$ | Action |
|---|---:|---:|---:|---:|---:|---|
| Off-topic hybrid noise ($\cos = 0.38$) | `0.025` | 12k / 3,000 | 38 | 35 | `< 0.20` floor | **Omit** (`0 B`) |
| Secondary lexical hit (rank 2–3, 200 chars) | `0.34–0.44` | 12k / 3,000 | 38 | 35 | `< 0.45` min prob | **1-line pointer** (`60` chars + `…`) |
| Strong hit, large early text (460 B) | `0.85` | 12k / 3,000 | 38 | 100 | `2,550 <= 3,800` | **1-line pointer** (`60` chars + `…`) |
| Strong hit, standard snippet (200 B) | `0.85` | 12k / 3,000 | 38 | 35 | `2,550 > 1,330` | **Push full** (`200` chars) |
| Strong hit, late 154k session (460 B) | `0.85` | 154k / 38,500 | 10 | 100 | `32,725 > 1,000` | **Push full** (avoids costly 154k round trip) |

When budget is tight, any `Full` candidate gracefully degrades to a 60-char one-line pointer (`- [id N · kind · date] <preview>…`) with a single batch pull footer `(… marks a cut text: footnote_get id=[...] gives all of it)`.

---

## 4. Shared `"already shown"` Log Across Hooks & MCP (`src/session_context.rs`, `src/mcp.rs`)

### Join Key Resolution

1. **Explicit file binding (`FOOTNOTE_CONTEXT_SESSION_FILE`, e.g. Codex):**
   - Preserved identically. When this env var is set, binding **fails closed** if the file is missing, unreadable, symlinked, or mismatched — it never falls back to process binding.
2. **Automatic parent-process join key (when `FOOTNOTE_CONTEXT_SESSION_FILE` is unset — Claude Code, Antigravity, generic MCP):**
   - Resolves kernel-verified `(parent_pid, parent_start)` (Windows `NtQueryInformationProcess` + `GetProcessTimes`; Linux `/proc/self/stat` + `/proc/<ppid>/stat`; macOS `getppid` + `ps -o lstart=`).
   - Keys the private state file `<state>/memory-hook/proc-<sha256[..16]>.json` by length-prefixed SHA-256 of `("proc", parent_pid, parent_start, project, canonical_cwd, canonical_db)`.
   - When a host invokes hooks through a transient command shell (`cmd.exe`, `sh`, `bash`, `pwsh`, etc.) while spawning MCP directly, hooks also sync the non-shell grandparent binding so shell-wrapped hooks join direct-spawned MCP seamlessly.
3. **Resident daemon proxy (`footnote --db <DB> mcp`):**
   - `local_session_meta()` resolves the caller's binding inside the proxy process (child of the agent) and transmits it over the authenticated mutual-HMAC daemon handshake (`client_handshake_with_meta` → `server_handshake_meta`, re-validated server-side).
   - Both standalone `serve --mcp` and daemon-proxied `footnote mcp` share the exact same shown-log.

### Bidirectional Sync & Security Invariants

| Invariant | Enforcement | Verified by |
|---|---|---|
| Hook → MCP dedup | `SessionStart`, `UserPromptSubmit`, `PreInvocation`, `PreToolUse`, and `PostToolUse` record complete deliveries; MCP `footnote_get` and `footnote_recall` (with or without explicit `project` arg) replace matches with `{"id": id, "already_shown": true}` / `[id] already shown in this session` | `tests/hook.rs`, `tests/mcp.rs` |
| MCP → Hook dedup | Complete, SQLite-verified (`PUBLIC_MEMORY`, `status='indexed'`, matching project scope) memories returned by MCP `footnote_recall` / `footnote_get` are written back to the shared shown-log so subsequent hooks skip them | `parent_process_binding_shares_shown_log_across_hook_and_mcp_with_full_isolation` |
| Concurrent session isolation | Distinct `(parent_pid, parent_start)` hashes to distinct `proc-<hash>.json` files; PID reuse after exit has a different `parent_start` | `process_binding_isolates_concurrent_pids_start_times_projects_and_cwds`, `tests/hook.rs` |
| Project / CWD isolation | Changing `project` or `canonical_cwd` changes the SHA-256 key; switching repo never reads another repo's shown-log | `src/session_context.rs`, `tests/hook.rs` |
| `personal` scope exclusion | `Binding::validate` rejects `personal`/`global`/`user`; `Delivery::note` and `verify_public_project_memories` enforce `PUBLIC_MEMORY` and exact project scope | `src/session_context.rs`, `tests/hook.rs` |
| Partial excerpts never suppress `footnote_get` | `Delivery::note` requires `hit["text"] == delivered`; truncated (`200`-char or `60`-char pointer) lines are never added | `tests/hook.rs` |
| `full: true` bypass | `footnote_get(full: true)` skips `already_shown` replacement and returns full text | `tests/hook.rs`, `tests/mcp.rs` |
| Stale text safety & compaction reset | `Delivery` matches `sha256(text)` (changed text is never suppressed); `SessionStart` resets the session's shown-log | `src/session_context.rs`, `tests/hook.rs` |

---

## 5. Replay Comparison (Before vs After)

Reproducible fixture modeled on `#60` (10 global preferences — 1 `binding`, 9 unpinned — plus `project-context`, 8 multi-sentence project rules, `lean_rules: true`, and multi-turn recall + MCP calls):

```bash
cargo test --locked --bin footnote replay_154k_session_measures_budget_and_zero_repeats_deterministically -- --nocapture
```

| Metric | Before (independent silos / uncapped per-event allocators) | After (`TurnAllocator` + cross-event host-turn cap + shared shown-log) | Delta |
|---|---:|---:|---:|
| `SessionStart` injected bytes (est. tokens) | `6,267 B` (`1,567 tok`) | `2,688 B` (`672 tok`, cap `3,400 B`) | **−57.1%** (`−895 tok`) |
| `UserPromptSubmit` Turn 1 bytes (est. tokens) | Uncapped silos (`> 1,160 B` recall + branch + skills) | `982 B` (`246 tok`, cap `1,200 B`, pointers on ranks 2–3) | Strictly `<= 300 tok` |
| `UserPromptSubmit` Turn 2 bytes (est. tokens) | Uncapped silos | `734 B` (`184 tok`, cap `1,200 B`, pointers on ranks 2–3) | Strictly `<= 300 tok` |
| Multi-event host Turn 1 total (`700 B` / `175` est. tok cap; prompt + `PreToolUse` + `PostToolUse` + `PostToolUseFailure`) | `1,030 B` (`258` est. tok; `+330 B` / `+47.1%` over `700 B` cap) | `636 B` (`159` est. tok: `199 B` + `204 B` + `233 B` + `0 B budget_full`) | **−38.3%**, strictly `<= 700 B` |
| Multi-event host Turn 2 regained allowance (est. tokens) | N/A | `271 B` (`68` est. tok; delivers deferred `PostToolUseFailure` fix) | Full allowance restored |
| Hook ↔ MCP duplicate full deliveries | Repeated on every Claude Code / Antigravity / daemon MCP call | **`0`** (`already_shown` in MCP; MCP-fetched skipped in hooks) | **−100% repeats** |
| Cache stability across identical sessions (`#242`) | Non-deterministic `joined_code` dir order | **Byte-identical** (`s1 == s2`, `p1_a == p1_b`, `p2_a == p2_b`, `multi-a == multi-b`) | Verified |
| `tools/list` serialized schema size | `<= 5,000 B` | **`<= 5,000 B`** (unchanged by this work; the cap is now `4,000 B`) | Compliant |
