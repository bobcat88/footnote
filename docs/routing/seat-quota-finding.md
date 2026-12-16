# Seat quota finding (#270, part of #261)

Flat-rate agent subscriptions optimize for quota headroom rather than per-token dollar spend. Issue #270 asks whether Footnote's model router can read remaining quota per seat so the picker can prefer the least-loaded seat.

**Verdict:** quota data is **partly available, already read per agent, and unavailable per seat**. Footnote already parses local rate-limit records per agent in `src/usage.rs`, but those records cannot identify or distinguish seats, and only Codex exposes remaining headroom. Issue #270 closes with this finding rather than adding a seat-quota reader to `footnote-fellowship`.

## Question and method

The question is whether Footnote can read remaining quota headroom per seat from non-secret files already present on the user's machine.

Only Footnote's own source code (`src/usage.rs`, `crates/core/src/routing.rs`, `crates/fellowship/src/lib.rs`, `apps/launcher/src/Usage.jsx`) and the local, non-secret file schemas it inspects were examined. No provider account endpoints, credentials, secret stores, live personal session directories, or undocumented local host services were probed.

## Findings by source

### T3 Code usage cache

T3 Code's local scan cache (`usage-scan-cache-v17.json`) records past token counts and scan progress only: `files`, `sources`, `coveredSince`, `version` (`17`), `models`, `sessions`, and per-session cursor state (`cs`, including `lastCumulativeUsage`). It contains no quota, rate-limit, remaining-headroom, or window-reset fields.

### T3 Code model-rates file

T3 Code's model-rates file (`usage-model-rates.json`) stores a `fetchedAtMs` timestamp alongside a LiteLLM pricing catalog. Rate fields such as `rpm`, `tpm`, and `tiered_pricing` are static per-model catalog defaults rather than live account or seat state.

### Codex session logs

Under `CODEX_HOME/sessions` and `CODEX_HOME/archived_sessions` (defaulting to `~/.codex`), Codex writes token-count events containing `payload.rate_limits.primary` and `payload.rate_limits.secondary`. Each window carries `used_percent`, `window_minutes`, and `resets_at`. Window lengths of `300` minutes map to `5h`, `10080` minutes map to `weekly`, and any other length formats as `{m}m`. This is genuine headroom data (share used plus reset time) and is already parsed by Footnote.

### Claude Code session logs

Under `CLAUDE_CONFIG_DIR/projects` (defaulting to `~/.claude`), Claude Code writes `apiErrorParams.rate_limit_info` (`rateLimitType` and `resetsAt`) only when a request is refused for hitting a rate limit. Footnote normalizes `five_hour` to `5h` and `seven_day` to `weekly` (keeping other labels as-is) and records `used_percent` as `100.0`. Because Claude Code never logs partial consumption before a refusal, this is an exhausted-until-reset yes/no signal rather than remaining headroom.

### DeepSeek Harness, Antigravity, Grok, and Pi

Footnote reads token counts for DeepSeek Harness under `DSH_HOME/sessions` (defaulting to `~/.dsh`) and for Antigravity under `GEMINI_HOME` (defaulting to `~/.gemini`) plus T3 Code's isolated Antigravity provider roots. Neither reader observes quota or rate-limit fields, and no local limit reader exists for DeepSeek Harness, Antigravity, Grok, or Pi.

### Provider account endpoints

Querying live provider billing or account-quota endpoints requires user credentials and external network requests. That sits outside Footnote's local, non-secret reader model and is out of scope.

## What Footnote already reads

Footnote already extracts and surfaces local per-agent rate limits without calling any external API:

- `src/usage.rs` `codex_limits` reads `payload.rate_limits.primary` and `payload.rate_limits.secondary` (`used_percent`, `window_minutes`, `resets_at`) on Codex token-count lines, mapping `300` minutes to `5h`, `10080` minutes to `weekly`, and other durations to `{m}m`.
- `src/usage.rs` `claude_line` reads `apiErrorParams.rate_limit_info` (`rateLimitType`, `resetsAt`) on refused Claude Code requests and records `used_percent: 100.0`.
- Both parsers store a `Limit` (`seen`, `used_percent`, `resets_at`) inside `FileState.limits`, keyed by `"agent|window"`, retaining the newest `seen` observation per key. In the sharded usage index layout, these limit snapshots are kept in the manifest so they remain available even when individual transcript shards are not loaded.
- `src/usage.rs` `sources` resolves a single root per agent from `CLAUDE_CONFIG_DIR` (`~/.claude`), `CODEX_HOME` (`~/.codex`), `DSH_HOME` (`~/.dsh`), and `GEMINI_HOME` (`~/.gemini`).
- `src/usage.rs` `current_limits` folds all indexed entries to keep the newest `Limit` per `agent|window`, drops entries whose `resets_at` is at or before the current time, and emits `limits.current[]` in `footnote usage` with fields `agent`, `window`, `used_percent`, `resets_at`, `resets_in_minutes`, and `seen_at`.
- This aggregation and manifest behavior is covered by unit tests `limits_keep_the_newest_per_window_and_drop_reset_ones` and `limits_come_from_the_manifest_when_the_shard_is_not_loaded` in `src/usage.rs`.
- The launcher renders `limits.current[]` in the "Rate limits" section of `apps/launcher/src/Usage.jsx`.

By contrast, the routing layer does not read quota state. `crates/core/src/routing.rs` stores `seat: Option<String>` on `DecisionRecord` and after-the-fact `BilledCost.quota_burn` and `BilledCost.quota_unit` on `OutcomeRecord`, with no limit reader. `crates/fellowship/src/lib.rs` is a pure `serde` crate with no I/O that passes `PickRequest.seat` through to `Pick.seat` unchanged.

## Gap to "per seat"

Four gaps separate Footnote's existing per-agent limit reader from per-seat quota routing:

1. **Agent keying vs. free-text seats:** `src/usage.rs` keys limits by `"agent|window"` under a single home directory per agent (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `DSH_HOME`, `GEMINI_HOME`), whereas routing accepts an arbitrary `seat` string (`PickRequest.seat` and `DecisionRecord.seat`). Nothing maps a `seat` label to an agent home directory or provider account.
2. **Multiple roots per provider:** Tracking multiple seats on the same provider (for example, two Codex subscriptions) would require scanning multiple distinct `CODEX_HOME` roots alongside an explicit seat-to-root mapping.
3. **Asymmetric provider signals:** Only Codex exposes remaining headroom prior to exhaustion. Claude Code exposes only a refusal-time exhausted-until-reset flag, and DeepSeek Harness, Antigravity, Grok, and Pi expose nothing.
4. **Crate boundary:** `crates/fellowship/` is intentionally pure with no filesystem I/O, while the session log reader lives in `src/usage.rs`. Adding direct log reading inside `footnote-fellowship` would violate that boundary.

## Decision

Close `#270` with this finding: **quota headroom is partly available per agent (already read by Footnote) and unavailable per seat**.

- The routing picker remains tier-only.
- `pick` in `crates/fellowship/src/lib.rs` stays pure and free of I/O.
- `PickRequest.seat` remains a pass-through field into `Pick.seat` and `DecisionRecord.seat`.

## Follow-up proposal

This proposal is documented for future work only; no follow-up issue is filed by `#270`.

If multi-seat flat-rate routing becomes a priority later, implement a seat-aware tie-breaker across the existing crate boundary:

1. Add an explicit, user-declared seat-to-home mapping (for example associating each seat name with its `CODEX_HOME` or `CLAUDE_CONFIG_DIR` root) so `src/` can read per-seat `limits.current` snapshots using the existing parsers in `src/usage.rs`.
2. Pass those snapshots as plain data into a pure tie-breaker function in `footnote-fellowship`, keeping `crates/fellowship/` free of I/O.
3. Apply provider-specific semantics in the tie-breaker:
   - Treat Codex snapshots as numeric headroom (`used_percent` within an active window before `resets_at`).
   - Treat Claude Code snapshots as exhausted-until-reset only (deprioritize or skip a seat while an active `100%` window has not reset, and never infer free headroom from the absence of a record).
   - Treat any snapshot whose `seen_at` exceeds a configured freshness bound, or whose window has already passed `resets_at`, as unknown rather than available.

## Limits of this finding

- **Unstable log formats:** Local session log fields (`payload.rate_limits`, `apiErrorParams.rate_limit_info`) are internal agent output, not a stable vendor API, and may change or disappear in future agent releases.
- **Expired reset means unknown, not `0%`:** A window whose `resets_at` timestamp has passed is dropped by `current_limits` and represents unknown usage, not `0%` used; consumption in the new window may already have occurred before the next local turn is written.
- **Claude absence is not headroom:** Claude Code's signal is strictly yes/no. Its `100%` record disappears once `resets_at` passes and reads as no data, and no data does not mean remaining headroom.
- **Snapshot freshness equals the last agent turn:** `seen_at` only updates when the agent logs a turn locally, so a snapshot can be stale whenever the agent has been idle or the same subscription has been used on another machine.
- **Non-standard window labels:** Codex windows whose `window_minutes` is neither `300` (`5h`) nor `10080` (`weekly`) appear as `{m}m`, so downstream consumers must not assume a fixed two-window enum.
- **No live provider verification:** Nothing in this finding was checked against live provider account endpoints or live user session caches.
