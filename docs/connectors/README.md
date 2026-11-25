# Connector catalog

MCP connectors that Footnote's maintainers have reviewed, for people who want to give their agent one more tool. Each
entry says, before any setup, what the connector does, where it comes from, which version was reviewed, which clients
it works with and what it can touch.

Footnote never installs a connector. You add one yourself, in your own agent client, with the commands in its entry,
and remove it the same way. No entry needs a credential; a connector that does would take it from the client's own
secret mechanism, never from this catalog.

| Connector | What it gives an agent | Version | Clients | Verified |
|---|---|---|---|---|
| [Filesystem, read-only](filesystem.md) | Read and search files in the folders you name; no writes | `2.4.0` | Claude Code, Codex | 2026-11-25 |

The same entries, for tools, are in [`catalog.json`](catalog.json). `python scripts/connectors_catalog.py --check`
validates it.

## Admitting a connector

An entry is added only when every item holds:

- **Source:** a public repository and a package from a public registry, both named in the entry.
- **Pinned:** an exact version (or a full commit for a source build), with the registry's integrity hash. A version
  range is refused. Dependencies that float within their own ranges are named.
- **Licence:** stated, and one that allows use at work.
- **Least access:** the entry starts the connector with its narrowest mode (read-only, one folder, no network) and lists
  every tool it exposes in that mode.
- **No secrets:** the entry and its commands hold no credential, token or private path.
- **Reversible:** remove commands for every client listed, and what (if anything) stays on disk afterwards.
- **Checked:** the enable, verify and remove steps are followed in a fresh client profile, and the entry's verification
  record names the client and connector versions, the tools listed and the read-only call.

Updating an entry to a new version repeats the review and the check; the entry keeps the date of the last review.

## Entry layout

`docs/connectors/<name>.md`, with these sections: Purpose, Provenance, Compatibility, Permissions, Enable, Verify,
Remove, Verification record. Its `catalog.json` record carries the same facts in fields (`source`, `runtime`,
`permissions`, `tools`, `clients` with `enable` / `verify` / `remove` commands, `verified`).
