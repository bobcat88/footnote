# Footnote

Footnote gives your AI coding agent a local memory, a searchable library of your documents and a map of your code. It
is one Apache-2.0 program that runs on your machine: your notes, memories and code graphs stay there. Every answer it
gives an agent names its source (file, line, hash) and says whether that source changed since it was indexed.

A separate company edition exists. This wiki covers the free edition only.

## The three products

| Product | What it is for | Page |
|---|---|---|
| **Memory** | Your agent remembers preferences, decisions, fixes and session handoffs between sessions, and recalls the relevant ones at the start of a task. | [Footnote Memory](Memory.md) |
| **Library** | Search your own folders (Markdown, text, Office files, PDFs) and cached documentation sites, with cited results. | [Footnote Library](Library.md) |
| **Code** | Ask where a function is defined, who calls it and what a change would affect, instead of reading whole files. | [Footnote Code](Code.md) |

Footnote also ships **Lean**: it shortens noisy shell output (test runs, builds, `git`) before your agent reads it,
and keeps the full text one command away. You can turn each product on or off on its own.

On Windows, the [Launcher](Launcher.md) is a tray app that shows what Footnote is doing and lets you review what your
agents saved.

## Where to start

1. [Install and update](Install-and-update.md): get the program on Windows or Linux.
2. [Connect your agent](Connect-your-agent.md): register Footnote with Claude Code, Codex or any other MCP agent.
3. Pick a product page above for what to do next.

Something not working? See [Troubleshooting and FAQ](Troubleshooting-and-FAQ.md). Questions about what leaves your
computer: [Privacy and data](Privacy-and-data.md).

## More

- Project site: <https://footnote-alpha.johanproust.workers.dev/>
- Source and releases: <https://gitlab.com/johanproust/footnote>
- Measured results behind every number: [BENCHMARKS.md](../../BENCHMARKS.md)
