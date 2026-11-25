# Connector catalog

MCP connectors that Footnote's maintainers have reviewed, for people who want to give their agent one more tool. Each
entry says, before any setup, what the connector does, where it comes from, which version was reviewed, which clients
it works with, what it can touch and how far its check went.

Footnote never installs a connector. You add one yourself, in your own agent client, with the commands in its entry,
and remove it the same way. No entry needs a credential; a connector that does would take it from the client's own
secret mechanism, never from this catalog.

| Connector | What it gives an agent | Version | Clients | Checked |
|---|---|---|---|---|
| [Filesystem, read-only](filesystem.md) | Read and search files in the folders you name; adds no tool that writes | `2.4.0` | Claude Code, Codex | 2026-11-25, partial: Windows 11 only; tools listed and called through the Inspector, not the clients |

The same entries, for tools, are in [`catalog.json`](catalog.json). `python scripts/connectors_catalog.py --check
--strict` validates it, in CI too.

## Admitting a connector

An entry is added only when every item holds:

- **Source:** a public repository and a package from a public registry, both named in the entry.
- **Pinned:** an exact version (or a full commit for a source build), with the registry's integrity hash. A version
  range is refused. Dependencies that float within their own ranges are named, with the versions installed on the
  check date.
- **Licence:** read from the repository's licence file at the commit the package was built from, not only from the
  registry metadata, and one that allows use at work.
- **Least access:** the entry starts the connector with its narrowest mode (read-only, one folder, no network), with
  the options that stop a client from widening it at run time (for example MCP Roots replacing the folders), and lists
  every tool it exposes in that mode. It says what the client's own tools can still do.
- **No secrets:** the entry and its commands hold no credential, token or private path.
- **Reversible:** remove commands for every client listed, and what (if anything) stays on disk afterwards.
- **Checked:** the enable, verify and remove steps are followed in a fresh client profile, and the entry's verification
  record names the client and connector versions, the platforms, the tools listed and the read-only call. Its status
  says how far that went: `passed` when every step ran in every listed client, `partial` with the steps, clients and
  platforms not run named in `verified.gaps`, `failed`, or `not-run`. Only `passed` and `partial` entries are listed.

Updating an entry to a new version repeats the review and the check; the entry keeps the date of the last review.

## Entry layout

`docs/connectors/<name>.md`, with these sections: Purpose, Provenance, Compatibility, Permissions, Enable, Verify,
Remove, Verification record. The page shows every command of its `catalog.json` record as it is, and names the package
only with its pinned version. The record carries the same facts in fields (`source`, `runtime`, `permissions`,
`tools`, `clients` with `enable` / `verify` / `remove` commands, `verified` with `status`, `date`, `clients` and
`gaps`).
