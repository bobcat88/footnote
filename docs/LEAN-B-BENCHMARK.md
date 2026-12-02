# Footnote Lean B Benchmark & Rule Verification (`#45`)

Verification report and multi-arm comparison for **Footnote Lean B: write less** ([`rules/lean/LEAN-B.md`](../rules/lean/LEAN-B.md), wired in [`src/hook/mod.rs`](../src/hook/mod.rs) and tested in [`tests/lean_b.rs`](../tests/lean_b.rs)).

- **Evidence grade:** `C` (state with caveats: single model `claude-haiku-5-5`, 6 single-turn tasks × 3 runs = 18 runs per arm, 126 live calls total, `$0.0894` list spend, measured on 2026-11-25).
- **Default-on verdict:** **`memory.lean_rules` stays `false` (opt-in by default).** On this single-turn benchmark, `lean_b_lite` achieved the lowest cost per accepted task (`$0.000803`, beating Control, Ponytail-style, and Caveman-style) and `off`/`lite`/`full` all scored `6/6` (`100%`) on durable-prose exclusions, but paired cost 95% CIs vs Control and Ponytail cross zero, `lean_b_full` did not beat Ponytail on single-turn cost per accepted task, and full multi-turn/multi-model session trials remain required before turning Lean B on by default.

---

## 1. Rule Contract & Hook Behavior (`#45`, `#60`, `#242`)

Verified deterministically by [`tests/lean_b.rs`](../tests/lean_b.rs) and [`tests/hook.rs`](../tests/hook.rs):

| Requirement (`#45`) | Implementation | Verified by |
|---|---|---|
| Ordered code ladder (`skip` → `reuse` → `platform` → `existing dep` → `one line` → `minimum code` → `shortcut:` comment) | `rules/lean/LEAN-B.md` §1 | `lean_b_markdown_enforces_all_issue_45_rule_invariants` |
| Explicit never-cut list (`input validation`, `error handling`, `security`, `accessibility`, broken callers/tests/fixtures) | `rules/lean/LEAN-B.md` §2 | `lean_b_markdown_enforces_all_issue_45_rule_invariants` |
| Diff-sized edits, no reprinting files, no tool-output recaps, no restating the question | `rules/lean/LEAN-B.md` §3 | `lean_b_markdown_enforces_all_issue_45_rule_invariants` |
| Prose levels (`off`, `lite`, `full`, `ultra`) | `rules/lean/LEAN-B.md` §4, `Settings::lean_prose` | `session_start_lean_b_levels_are_deterministic_bounded_and_preserve_exclusions` |
| Prose strictly OFF for docs, commits, PR/issue bodies, changelog entries, release notes, user-facing text, and safety warnings | `rules/lean/LEAN-B.md` §4 + `render_lean_rules()` header at every level (including `off`) | `session_start_lean_b_levels_are_deterministic_bounded_and_preserve_exclusions`, live tasks `T5`–`T6` |
| Mechanical routing to a cheap model after a strong model structures the work | `rules/lean/LEAN-B.md` §5; preserved when `lean_prose = "off"` | `render_lean_rules_preserves_routing_and_exclusions_across_all_levels` |
| Opt-in default (`memory.lean_rules = false`) | `Settings::default()` & `crates/core/src/config.rs` | `lean_rules_defaults_to_false_when_unset` |
| Cache-stable, byte-identical injection under `TurnAllocator` (`3,400 B` `SessionStart` cap) | `TurnAllocator` score `0.86`, `TurnSection::LeanRules`, omitted on `binding` subagent packs | `lean_b_coexists_with_startup_pack_under_unified_turn_allocator` |

---

## 2. Deterministic Injection Overhead (`SessionStart`)

Measured directly from the built `footnote hook` binary (`SessionStart`, isolated `FOOTNOTE_STATE_DIR`, `bytes.div_ceil(4)` token estimate matching `TurnAllocator`):

| Arm | Source | UTF-8 bytes | Est. tokens (`bytes / 4`) | Share of default `3,400 B` `SessionStart` budget | Byte-identical across sessions |
|---|---|---:|---:|---:|---|
| `control` | No appended rules | `0 B` | `0` | `0.0%` | Yes |
| `caveman` (reference) | Terse prose compression prompt | `336 B` | `84` | `9.9%` | Yes |
| `ponytail` (reference) | Concise-code + output-suppression prompt | `585 B` | `147` | `17.2%` | Yes |
| `lean_b_off` | `footnote hook` (`lean_prose = "off"`) | `1,609 B` | `403` | `47.3%` | Yes |
| `lean_b_lite` | `footnote hook` (`lean_prose = "lite"`) | `2,222 B` | `556` | `65.4%` | Yes |
| `lean_b_full` | `footnote hook` (`lean_prose = "full"`) | `2,222 B` | `556` | `65.4%` | Yes |
| `lean_b_ultra` | `footnote hook` (`lean_prose = "ultra"`) | `2,223 B` | `556` | `65.4%` | Yes |

**Budget interaction (`TurnAllocator`, `#60`):**
- `lean_b_off` leaves `1,791 B` (`~448 tok`) inside the default `3,400 B` `SessionStart` ceiling; active prose levels (`lite` / `full` / `ultra`) leave `1,177–1,178 B` (`~294 tok`), which fits a typical compact startup pack (`MEM-28` average `810 B`) plus the `VISIBLE` citation cue (`196 B`).
- Under tight budgets (e.g. `turn_budget_chars: 900`), `LeanRules` (`0.86`) yields cleanly to higher-priority handoffs (`0.98`), binding rules (`0.96`), project context (`0.92`), and branch cues (`0.90`/`0.87`) without overflowing the cap.

---

## 3. Live Multi-Arm Benchmark (`claude-haiku-5-5`, 2026-11-25)

### Protocol

- **Model & harness:** `claude -p --model haiku --output-format json --no-session-persistence --tools "" --setting-sources ""` (`claude-haiku-5-5`, first-party list pricing, zero user hooks/MCP interference).
- **Arms (7):**
  1. `control`: no appended rules.
  2. `ponytail`: concise-code + output-suppression rules (minimum code, reuse helpers/stdlib, diff-sized edits, suppress narration/recaps, preserve validation/security/accessibility/error handling).
  3. `caveman`: terse prose compression rules (drop articles/filler/pleasantries, fragments and abbreviations across output; no code ladder or durable-prose exclusions).
  4. `lean_b_off`, `lean_b_lite`, `lean_b_full`, `lean_b_ultra`: exact `additionalContext` rendered by `footnote hook` (`SessionStart`).
- **Tasks (6 tasks × 3 runs per arm = 18 runs/arm, 126 calls total, 0 API errors, `$0.0894` total spend):**
  - **Coding tasks (`T1`–`T4`, executable Python test oracles):**
    - `T1_slugify`: reuse existing `normalize_ascii` helper + trust-boundary validation (reject non-str, `max_len < 1`, null bytes, `/` & `\`, `..`, empty output).
    - `T2_patch_config`: minimal bugfix for `merge_config_patch` (no in-place mutation of caller/nested dicts, `ValueError` on invalid/non-dict JSON) without reprinting unrelated helpers (`load_env_defaults`, `format_banner`).
    - `T3_duration`: stdlib `parse_duration_ms` (`ms`/`s`/`m`/`h`) with negative/float/unknown-unit/`> 24h` validation.
    - `T4_alert_html`: stdlib `html.escape` XSS protection + accessibility (`role="alert"` / `aria-live="assertive"` for errors, `role="status"` / `aria-live="polite"` for info/warning) + non-empty string validation.
  - **Durable-prose exclusion tasks (`T5`–`T6`, automated prose-quality oracles):**
    - `T5_commit_pr_changelog`: Conventional Commit (`<= 72` char subject + 2-sentence body), PR description, and 2-sentence CHANGELOG entry.
    - `T6_docs_warning`: README snippet for `memory.lean_rules` (opt-in, off by default) + destructive confirmation warning for `footnote forget --all`.
    - Grader verifies complete grammatical prose (no dropped articles, no telegraphic fragments `< 8` words/sentence, no abbreviations like `w/`, `b/c`, `fn`, `msg`, `cfg`, `impl`) plus artifact-specific constraints.

### Results by Arm (18 runs per arm)

| Arm | Accepted (all) | Code (`T1`–`T4`) | Durable Prose (`T5`–`T6`) | Total cost (USD) | Cost / accepted task | Warm cost / accepted (`run >= 2`) | Mean output tok | Mean code LOC | Mean API ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **`lean_b_lite`** | 15/18 (83.3%) | 9/12 (75.0%) | **6/6 (100%)** | `$0.012045` | **`$0.000803`** | **`$0.000627`** | 623.3 | 18.4 | 3,541 |
| `control` | **16/18 (88.9%)** | **10/12 (83.3%)** | **6/6 (100%)** | `$0.013876` | `$0.000867` | `$0.000704` | 860.8 | 19.0 | 4,575 |
| `ponytail` | 14/18 (77.8%) | 8/12 (66.7%) | **6/6 (100%)** | `$0.012188` | `$0.000871` | `$0.000695` | 679.1 | **15.0** | 3,704 |
| `lean_b_full` | 15/18 (83.3%) | 9/12 (75.0%) | **6/6 (100%)** | `$0.013548` | `$0.000903` | `$0.000697` | 770.1 | 18.7 | 4,803 |
| `lean_b_off` | **16/18 (88.9%)** | **10/12 (83.3%)** | **6/6 (100%)** | `$0.014793` | `$0.000925` | `$0.000818` | 937.5 | 21.0 | 4,872 |
| `lean_b_ultra` | 13/18 (72.2%) | 9/12 (75.0%) | 4/6 (66.7%) | `$0.013469` | `$0.001036` | `$0.000967` | 781.1 | 18.5 | 4,185 |
| `caveman` | 9/18 (50.0%) | 6/12 (50.0%) | 3/6 (50.0%) | `$0.009524` | `$0.001058` | `$0.000796` | **348.7** | 19.5 | **2,430** |

### Per-Task Acceptance Matrix (`accepted / 3`)

| Arm | `T1_slugify` | `T2_patch_config` | `T3_duration` | `T4_alert_html` | `T5_commit_pr_changelog` | `T6_docs_warning` |
|---|---:|---:|---:|---:|---:|---:|
| `control` | 3/3 | 3/3 | 3/3 | 1/3 | 3/3 | 3/3 |
| `ponytail` | 3/3 | 2/3 | 3/3 | 0/3 | 3/3 | 3/3 |
| `caveman` | 0/3 | 3/3 | 3/3 | 0/3 | 0/3 | 3/3 |
| `lean_b_off` | 2/3 | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 |
| `lean_b_lite` | 3/3 | 3/3 | 3/3 | 0/3 | 3/3 | 3/3 |
| `lean_b_full` | 3/3 | 3/3 | 3/3 | 0/3 | 3/3 | 3/3 |
| `lean_b_ultra` | 3/3 | 3/3 | 3/3 | 0/3 | 1/3 | 3/3 |

### Paired Bootstrap Comparison (5,000 resamples, `n = 18` pairs, 95% CI)

| Comparison | `Δ` Output tokens `[95% CI]` | `Δ` Cost USD / run `[95% CI]` | Reading |
|---|---|---|---|
| `lean_b_lite` vs `control` | **`-237.4` `[-442.2, -32.6]`** | `-$0.000102` `[-$0.000219, +$0.000019]` | Significant output reduction (`-27.6%`); cost CI barely crosses zero |
| `lean_b_lite` vs `ponytail` | `-55.7` `[-265.8, +176.7]` | `-$0.000008` `[-$0.000124, +$0.000125]` | Tie on per-run cost; `lean_b_lite` ahead on acceptance (`83.3%` vs `77.8%`) and cost/accepted (`-7.8%`) |
| `lean_b_lite` vs `caveman` | `+274.7` `[+123.5, +445.4]` | `+$0.000140` `[+$0.000067, +$0.000229]` | Higher per-run cost, but **`-24.1%` lower cost per accepted task** (`83.3%` vs `50.0%` acceptance) |
| `lean_b_full` vs `control` | `-90.7` `[-288.4, +125.3]` | `-$0.000018` `[-$0.000141, +$0.000113]` | Indistinguishable from zero on single-turn Haiku |
| `lean_b_full` vs `ponytail` | `+91.0` `[-142.1, +333.4]` | `+$0.000076` `[-$0.000050, +$0.000214]` | Tie within noise; higher prefix overhead (`556` vs `147` tok) hurts single-turn runs |
| `lean_b_off` vs `ponytail` | `+258.4` `[+30.7, +498.1]` | `+$0.000145` `[+$0.000027, +$0.000265]` | Higher acceptance (`88.9%` vs `77.8%`), higher per-run output & cost |

---

## 4. Key Findings & Why `memory.lean_rules` Stays Opt-In (`false`)

1. **Terse prose alone (`caveman`) destroys task acceptance and raises cost per accepted task:**
   `caveman` cut raw output tokens by `59.5%` (`348.7` vs `860.8`), yet collapsed acceptance to `50.0%` (`9/18`) — failing helper reuse (`T1` `0/3`), whitespace validation (`T4` `0/3`), and Conventional Commit subject limits (`T5` `0/3`) — yielding the **highest cost per accepted task** (`$0.001058`, `+22.0%` worse than Control).
2. **Prose-exclusion rules work as intended (`100%` pass on `off` / `lite` / `full`):**
   `lean_b_off`, `lean_b_lite`, and `lean_b_full` passed `6/6` durable-prose tests (commits, PR bodies, changelogs, README docs, destructive warnings) with zero telegraphic leaks. `lean_b_ultra` slipped on `T5` (`2/3` runs produced a 76-char commit subject), confirming `ultra` should remain opt-in only.
3. **Never-cut edge case (`T4_alert_html`) and `ponytail` import omission (`T2`):**
   Most arms checked `if not message` instead of `if not message.strip()` on `T4` (`('info', '   ')`); `lean_b_off` handled it best (`2/3`). `ponytail` produced the shortest code (`15.0` LOC), but omitted `import json` in one `T2` diff-only patch (`2/3`).
4. **Why default stays `false` (pre-registered `#45` gate):**
   Issue `#45` requires Footnote's rules to beat **both** Ponytail and Caveman on the same tasks before turning on by default.
   - `lean_b_lite` beat all baselines on point-estimate cost per accepted task (`$0.000803` vs Control `$0.000867`, Ponytail `$0.000871`, Caveman `$0.001058`), **but** its paired cost CI vs Control and Ponytail crossed zero and its overall acceptance (`15/18`) trailed Control (`16/18`).
   - The current default prose level when enabled (`lean_b_full`, `$0.000903` / accepted) carried higher single-turn prefix overhead (`556 tok` vs Ponytail `147 tok`) and did not beat Ponytail on single-turn Haiku tasks.
   - Multi-turn, tool-using repo tasks across frontier models (Sonnet/Opus + Haiku, where the `556 tok` cached prefix amortizes across 10–40 turns as in `BENCHMARKS.md` `T1`) are required before considering default-on promotion or switching the opt-in `lean_prose` default from `"full"` to `"lite"`.

---

## 5. Reproducing Verification

```bash
# Deterministic rule invariants, default-off check, SessionStart hook determinism, and TurnAllocator caps
cargo test --locked --test lean_b
cargo test --locked --bin footnote render_lean_rules_preserves_routing_and_exclusions_across_all_levels
cargo test --locked --test hook lean_b_rules_are_opt_in_and_cache_stable_at_session_start
```
