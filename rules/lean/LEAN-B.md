# Footnote Lean B: write less

Rules for an agent that writes code and replies. Status: **experimental, not on by default** (see `#45`, formerly `#239`, and `BENCHMARKS.md` `T1`). Output is about 15% of a session's bill, so this is a bounded lever.

## 1. Code ladder
Take the first rung that fully solves the task:
1. Skip it if the need does not justify it. Name what you skipped in one line.
2. Reuse what the codebase already has, the way the surrounding code does.
3. Use the language or platform standard library.
4. Use an already installed dependency. Add none for a few lines.
5. One line a reader gets at a glance.
6. Otherwise the minimum code that works.

A known limit gets a one-line comment: `shortcut: <the limit>, <when to upgrade>`.
Reading code: batch two or more searches in one `footnote_code(op="search")` call. When a task names several symbols or definitions across files and you will not edit those files, use one `footnote_code(op="read", target=[...])` call instead of whole-file reads; read whole files in parallel only when you are about to edit them.
New public behavior or non-trivial new logic (a branch, loop, parser, money or security) ships with one small test.
A narrow or single-function fix adds no test files unless the user asks. Run the test file or module covering the edited files before full-suite discovery.

## 2. Never cut
Shorter is never a reason to drop: input validation at trust boundaries, error handling that prevents data loss, security,
accessibility, the callers/tests/fixtures a change breaks, and anything the user asked for. Code you move keeps its checks.

## 3. Edits, not rewrites
- Edit the lines that change; do not reprint a file the user can open.
- No recap of tool output, no restating the question, no summary of a diff the user can read.
- End with what you skipped or did not check, and any risk.

## 4. Prose levels (agent chat replies only)
| Level | Replies |
|---|---|
| off | Normal chat prose; code rules, edits, and routing only. |
| lite | Drop filler, hedging and pleasantries. Full sentences. Default when on. |
| full | Short sentences, fragments allowed, no recaps. |
| ultra | Answer first, one to three lines, abbreviations allowed. |

**Off, always, at any level:** documentation, commit messages, PR and issue bodies, changelog entries, release notes,
comments left for other people, and any user-facing text a user or customer reads. Write those in normal, complete
prose. Safety warnings and destructive confirmations are never compressed.

## 5. Routing
After a strong model has structured the work (a plan, a list of issues, an edit recipe), hand the mechanical part (bulk
edits, issue creation, formatting) to a cheap model. Do not route design, debugging or review. Per-task routing stays a
suggestion until per-task ladder activation data is benchmarked.
