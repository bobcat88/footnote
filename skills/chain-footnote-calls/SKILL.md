---
name: chain-footnote-calls
description: "Use when answering a question needs three or more dependent Footnote CLI lookups in a row, such as diff impact then tests then callers, or a symbol then its callers then the memories on those files. Write one short read-only script over the footnote CLI that filters the JSON itself and prints only the final answer with path:line citations. Worked examples: impact_with_tests.sh and callers_with_memories.py. Not for independent lookups, a single lookup, or any write."
license: MIT
---

# Chain Footnote calls

## When to use
- Each step needs the previous step's output: diff, then symbols, then tests, then callers.
- You need the final answer, not every intermediate JSON document.

## When not to use
- Independent lookups: call the tools in parallel instead.
- One lookup: call `footnote code-impact NAME` or `footnote find QUERY` directly.
- Any write: `footnote remember`, `forget`, `memory-tag`, `code-refactor` apply. Scripts here never write project or memory state.

## How
1. Run each command once and read the real keys. Never guess a field.
2. Write the script in a scratch folder outside the repository, or adapt an example.
3. Filter inside the script with `python -I -c` (or `jq` when installed). Print only answer lines.
4. Cite every item as `path:line`. Use `call_line` for callers and the definition's `lines[0]` for symbols.
5. Cap each list and print `... N more`. Keep output under 40 lines.

## Script rules
- Read-only: `footnote` read commands only. No network, no `git fetch`, no `curl`.
- Write nothing except a temp directory removed on exit.
- `footnote` exits `1` on command or response-cap errors, or `2` on invalid CLI arguments, printing `{"error": ...}` to stdout (stderr in `serve`/`mcp` mode). Capture stdout and exit code instead of letting `set -e` abort before checking `"error"`.
- Strip `\r` from Windows output before using it as a list.

## Gotchas
- `counts.tests` in `code-impact` counts tests across the whole impact radius, not tests of that one symbol.
- `found` lists every file with a matching name. It has no line numbers, so cite the `--diff` entry or `footnote code` for the definition line.
- `code-impact` needs a built graph. Run `footnote code-index .` once per checkout.

## Examples
- `scripts/impact_with_tests.sh [BASE]`: `--diff` impact, then changed symbols with tests, then their callers. BASE defaults to `HEAD~30`.
- `scripts/callers_with_memories.py [SYMBOL]`: symbol, then its direct callers, then the memories the impact radius anchors.
