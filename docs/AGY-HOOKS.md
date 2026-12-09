# Antigravity (`agy`) Hook Interception

Reference and anonymized measurement record for Issue `#65` (including merged `#569`): intercepting Antigravity tool calls with Footnote's cheaper equivalents via `footnote hook lean`.

## 1. Hook Configuration & Live Verification

Antigravity discovers lifecycle hooks from:

- **CLI / standalone global config:** `~/.gemini/config/hooks.json`
- **T3 Code isolated provider config:** `~/.t3/userdata/providers/antigravity/<provider-hash>/config/hooks.json`
- **Custom home override:** `$GEMINI_HOME/config/hooks.json` (when `$GEMINI_HOME` is inside `$HOME`)

`footnote install --lean` installs a top-level `"footnote-lean"` entry into every detected Antigravity `config/hooks.json`, using two disjoint `PreToolUse` matcher groups:

```json
{
  "footnote-lean": {
    "PreToolUse": [
      {
        "matcher": "run_command",
        "hooks": [{ "type": "command", "command": "footnote hook lean", "timeout": 5 }]
      },
      {
        "matcher": "read_file|view_file|edit_file|write_file|write_to_file|sed_file|multi_edit|replace_file_content|multi_replace_file_content|grep_search",
        "hooks": [{ "type": "command", "command": "footnote hook lean", "timeout": 5 }]
      }
    ]
  }
}
```

- `footnote uninstall --lean` removes only the `"footnote-lean"` key from each detected `hooks.json`, preserving `"footnote-memory"` and third-party hooks.
- Live verification on Windows under T3 Code confirmed both `~/.gemini/config/hooks.json` and the isolated T3 provider `config/hooks.json` are wired, and that T3 Code's Antigravity harness actively executes `footnote hook lean` on `PreToolUse` (rewriting `CommandLine` arguments with `overwrite` and returning compacted `footnote run` output).

## 2. Antigravity `PreToolUse` Wire Contract

- **Stdin (camelCase protojson):**
  - `hookEventName`: `"PreToolUse"`
  - `conversationId` / `sessionId`: conversation identifier
  - `stepIdx`: monotonic conversation step index
  - `cwd`, `workspaceRoot`, `workspacePaths`: active workspace roots
  - `transcriptPath`, `lastUserInput`: transcript file and latest user message
  - `toolCall`: `{"id": "...", "name": "...", "args": {...}}`
- **Stdout:**
  - `{"decision": "allow"}` — required on passthrough (an empty `{}` is treated as a denial).
  - `{"decision": "allow", "overwrite": {"CommandLine": "..."}}` — shallow top-level merge into `toolCall.args` (used for `run_command` wrapping).
  - `{"decision": "allow", "reason": "..."}` — allows the tool call while passing concise guidance (used for `grep_search` when a Footnote Code index exists).
  - `{"decision": "deny", "reason": "..."}` — blocks execution and shows `reason` directly to the agent (cannot replace a tool result directly; used for Code Graph outlines, oversized unindexed file caps, and unchanged repeat whole-file read denials).

## 3. Anonymized Aggregate Measurements (Local T3 Antigravity Corpus)

Measured read-only across **143** local T3 Antigravity conversations (**142** with tool calls; zero private paths, filenames, or contents recorded):

| Metric | Count | Notes |
|---|---:|---|
| Total `read_file` calls | 5,629 | 3,297 ranged (`StartLine`/`EndLine`/`ByteOffset`), 2,332 whole-file |
| Non-exempt whole-file reads | 2,103 | Excludes images/PDFs/notebooks; 861 still on disk, 1,242 in deleted worktrees/temp paths |
| Still-existing code whole reads | 203 | **28** (13.8%) are >= 500 lines (eligible for Code Graph outline-first) |
| Still-existing unindexed non-code whole reads >= 2,000 lines or >= 128 KiB | 2 | Eligible for `read_cap` size/line-count summary |
| Unchanged repeat whole-file reads (0 edits/writes between reads) | **79** | vs. 12 repeat whole reads after an `edit_file`/`write_file` |
| Unchanged repeat whole reads within <= 5 / 10 / 15 / **20** / 30 steps | 13 / 19 / 21 / **24** / 25 | 54 occurred after > 30 steps (long sessions where context may have compacted) |
| Bytes re-loaded by still-existing unchanged repeat whole reads | 387,594 B | Across 73 still-existing repeats (~97k tokens) |
| `(session, file)` pairs read 3+ times | 298 pairs | 1,506 total reads (51 unchanged whole-file repeats; remainder are ranged slices) |
| `grep_search` calls | 0 | T3 ACP sessions run `rg`/`grep`/`Select-String` via `run_command` instead |
| `run_command` calls | 3,862 | 1,496 include search or listing commands (`rg`, `grep`, `Get-ChildItem`, `ls`, `find`, `Select-String`) |

### Window Selection (`K = 20` steps)

In the observed distribution, short-to-medium-range unchanged whole-file re-reads plateau around 20–30 steps (24 at <= 20 steps vs. 25 at <= 30 steps), while the remaining 54 occur much later (> 30 steps) when earlier context may legitimately have been compacted. Setting the active re-read guard window to **`K = 20` intervening steps** captures the redundant hot-context repeats while ensuring long conversations are never wedged.

## 4. Shipped Interceptions & Fail-Open Invariants

All interceptions run inside `footnote hook lean` (`PreToolUse`) with strict fail-open behavior (any I/O, parse, or missing-metadata error returns `{"decision": "allow"}`):

1. **Graph-first outline for large indexed code files (`read_file` / `view_file`, whole-file, >= 500 lines):**
   - Denies with the Code Graph symbol outline (`lines, kind, name`) and asks the agent to re-read with `StartLine` and `EndLine`.
   - Ranged reads (`StartLine`, `EndLine`, or `ByteOffset` present and non-null) always pass through.
2. **Oversized unindexed file cap (`read_file` / `view_file`, whole-file, >= 2,000 lines or >= 128 KiB):**
   - Denies with size, line count, and `StartLine`/`EndLine` guidance (never content lines; skips ignored paths and sampled secret lines to let the host decide).
   - Fails open when the file is named in `lastUserInput` or a `USER_INPUT` row of `transcriptPath`, when `transcriptPath` is missing/unreadable, or for binary/media extensions.
3. **Unchanged whole-file re-read guard (`#569`, `read_file` / `view_file`):**
   - Tracks `(canonical_path_hash, size, mtime_ns, sha256, step)` per hashed `conversationId` in `<state_dir>/lean-read-cache/<conv_hash>.json` (private directory via `ensure_private_dir`; no plaintext file paths stored on disk).
   - Denies an identical whole-file repeat within `K = 20` steps, stating the file is unchanged since step `N` and suggesting reusing context or passing `StartLine` and `EndLine`.
   - **Never blocks:**
     - Any ranged read (`StartLine`, `EndLine`, or `ByteOffset`).
     - Any image, PDF, notebook, audio/video, or binary file.
     - Any read after `edit_file` / `write_file` / `write_to_file` / `sed_file` / `multi_edit` / `replace_file_content` / `multi_replace_file_content` on that path (immediately invalidated on `PreToolUse`).
     - Any read after the file's size, mtime, or SHA-256 changes on disk (including changes made via `run_command` or external tools).
     - Any read after more than `K = 20` intervening steps (window expires and refreshes).
4. **Workspace Code Graph guidance on `grep_search`:**
   - Always returns `{"decision": "allow"}`; when an indexed Footnote Code graph exists for the workspace, includes a concise `reason` pointing to `footnote_code` / `footnote grep`.
5. **Shell compaction on `run_command`:**
   - Continues wrapping eligible external commands (`rg`, `grep`, `git`, `cargo`, `pytest`, etc.) with `footnote run -- ...` via `overwrite.CommandLine` (appending an explicit `.` operand for bare pathless workspace `rg` invocations so non-TTY harnesses never default `rg` to reading empty `stdin`), while leaving PowerShell cmdlets like `Get-ChildItem` untouched.

## 5. Shell rewrite and permissions (`#546`, `#576`)

`footnote hook lean` rewrites shell commands to `footnote run -- ...` to shrink output. It must not grant permission: a command the user would be asked about (`git push --force`, `gh pr merge`, `make deploy`, `rm -rf`, or any command gated by user policy) is still asked about after the rewrite.

| Host | Output on a rewrite | Why |
|---|---|---|
| Claude Code | `{"hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": {...}}}`, no `permissionDecision` | Claude Code documents `updatedInput` combined with `allow` (skips the prompt) or `ask` (always prompts, even for commands the user's rules allow). With no decision, the user's allow, ask and deny rules and prompts evaluate the rewritten command as usual. |
| Codex | none: the command runs unchanged | Verified on `codex-cli 0.174.0` (2026-12-09): Codex still rejects `PreToolUse` `updatedInput` without `permissionDecision: "allow"`, rejects `permissionDecision: "ask"`, fails closed on `PermissionRequest` `updatedInput`, and provides no shell output replacement field in `PostToolUse`. Footnote does not rewrite for Codex until a safe route exists. Logged as `codex-needs-allow`. |
| Antigravity | `{"decision": "allow", "overwrite": {...}}` (unchanged) | Antigravity treats a missing `decision` as a denial, so the hook already answers `allow` on every passthrough. The rewrite grants nothing a passthrough did not. |

### Codex safe-route evaluation (`#576`, `codex-cli 0.174.0`, 2026-12-09)

Inspected the embedded hook JSON schemas and runtime validator strings in `codex-cli 0.174.0` against all three candidate routes:

1. **(a) Neutral or `"ask"` `PreToolUse` `updatedInput` — not supported.** The `pre-tool-use.command.output` validator rejects `updatedInput` without `permissionDecision: "allow"` (`PreToolUse hook returned updatedInput without permissionDecision:allow`) and rejects `"ask"` (`PreToolUse hook returned unsupported permissionDecision:ask`). `PermissionRequest` also fails closed on `updatedInput` (`PermissionRequest hook returned unsupported updatedInput`; schema marks it reserved for future input rewriting).
2. **(b) `PostToolUse` output filtering / replacement — not supported.** The `post-tool-use.command.output` schema sets `additionalProperties: false` and defines only `hookEventName`, `additionalContext`, and `updatedMCPToolOutput` (and runtime validation rejects `updatedMCPToolOutput` and `suppressOutput`). No field exists to replace or compact `Bash` `tool_response` output after execution.
3. **(c) Allowlisting "always-auto-run" commands with `permissionDecision: "allow"` — unsafe.** Under `approval_policy = "untrusted"` or user/managed `execpolicy` rules (`prompt` / `forbidden`), Codex can prompt on or forbid read-only and test commands (`git status`, `rg`, `cargo test`). The `pre-tool-use.command.input` payload does not expose `approval_policy` or active `execpolicy` rules, so Footnote cannot prove a command would auto-run without prompting; emitting `"allow"` would violate the permission invariant.

**Decision:** Keep `Pass("codex-needs-allow")` until Codex either accepts `PreToolUse` `updatedInput` without `permissionDecision: "allow"` (preserving Codex's own approval/execpolicy evaluation) or adds shell `tool_response` replacement to `PostToolUse`.

Verified against the hook documentation of Claude Code on 2026-12-05 (code.claude.com/docs/en/hooks; `updatedInput` with no decision inferred from that text, not exercised live) and directly against the `codex-cli 0.174.0` binary schemas and validators on 2026-12-09.
