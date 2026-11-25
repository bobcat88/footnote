# Connector catalog

MCP connectors that Footnote's maintainers have reviewed, for people who want to give their agent one more tool. Each
entry says, before any setup, what the connector does, where it comes from, which version was reviewed, which clients
it works with, what it can touch and how far its check went.

Footnote never installs a connector. You add one yourself, in your own agent client, with the commands in its entry,
and remove it the same way. No entry needs a credential; a connector that does would take it from the client's own
secret mechanism, never from this catalog.

| Connector | What it gives an agent | Version | Clients | Checked |
|---|---|---|---|---|
| [Filesystem, read-only](filesystem.md) | Read and search files in the folders you name; adds no tool that writes | `2.4.0` | Claude Code, Codex | 2026-11-25, partial: Windows 11 only; tools listed and called through the Inspector, not in a client session |

The same entries, for tools, are in [`catalog.json`](catalog.json). `python scripts/connectors_catalog.py --check
--strict` validates it, in CI too.

## Admitting a connector

An entry is added only when every item holds:

- **Source:** a public repository and a package on the public npm registry, both named in the entry. npm is the only
  registry the validator handles so far; a source build or another registry would need its own pin and run rules.
- **Pinned:** an exact version with the registry's integrity hash. A version range is refused. Dependencies that float
  within their own ranges are named, with the versions installed on the check date.
- **Licence:** read from the repository's licence file at the commit the package was built from, not only from the
  registry metadata, and one that allows use at work.
- **Least access:** the entry starts the connector with its narrowest mode (read-only, one folder, no network), with
  the options that stop a client from widening it at run time (for example MCP Roots replacing the folders), and lists
  every tool it exposes in that mode. It says what the client's own tools can still do.
- **No secrets:** the entry and its commands hold no credential, token or private path.
- **Reversible:** remove commands for every client listed, and what (if anything) stays on disk afterwards.
- **Checked:** the enable, verify and remove steps are followed in a fresh client profile, and the entry's verification
  record names the client and connector versions, the platforms, the tools listed, the read-only call and the saved
  output each row rests on. Its status says how far that went: `passed` when every step ran in every listed client,
  `partial` with the steps, clients and platforms not run named in `verified.gaps`, `failed`, or `not-run`. Only
  `passed` and `partial` entries are listed. Whether a `partial` check is enough for a given use is the maintainers'
  call, and the reader's: its gaps say what it does not cover.

Updating an entry to a new version repeats the review and the check; the entry keeps the date of the last review.

## Entry layout

`docs/connectors/<name>.md`, with these sections: Purpose, Provenance, Compatibility, Permissions, Enable, Verify,
Remove, Verification record. Each command of its `catalog.json` record is a whole line of a code block on the page,
the page names the package only with its pinned version, and it says `Status: **<status>**` as the record does; the
table above gives the same version and status. The record carries the same facts in fields (`source`, `runtime`,
`permissions`, `tools`, `clients` with `enable` / `verify` / `remove` commands, `verified` with `status`, `date`,
`clients`, `tools_listed`, `checked` and `gaps`).

Every command, in `catalog.json` or in a code block of a page, must run `npx` packages pinned to an exact version, from
the default registry, with no option the validator does not know, and no other runner (`npm exec`, `pnpm dlx`,
`bunx`, ...) or shell command string.
