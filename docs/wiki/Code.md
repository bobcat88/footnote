# Footnote Code

Use this page to let your agent ask who calls a function, what a change would affect, and how a project is laid out,
without reading every file. Footnote Code builds a graph of your project's definitions, calls and imports on your
machine and answers from it.

## Build the graph

Inside a project you trust:

```bash
footnote code-index .
```

- **The built-in parser** reads Rust, TypeScript and TSX, JavaScript, Python, Java, Go, C and COBOL without running project code.
  C covers `.c` and C headers. COBOL covers `.cbl`, `.cob`, `.cobol` and `.cpy` in fixed and free formats.
- **For C++**, run `footnote plugins install lang-cpp --yes` once, then rerun `footnote code-index .`.
  Without the module, Footnote skips C++ files and reports the count and install command.
  A `.h` file follows its folder's sources. In a mostly C++ project, headers in a separate include folder also use C++.
  Template calls can point to several visible overloads because the parser does not instantiate templates.
- **Compiler-grade links** replace the parser's links for Rust, TypeScript or JavaScript, and Python when
  `rust-analyzer`, `scip-typescript` or `scip-python` is installed. `footnote code-index --deep --no-install .` reports
  which are present and never installs anything.
- **Trust check.** For Rust, `rust-analyzer scip` builds the project, which runs its build scripts and procedural
  macros. Index only code you trust.
- **Left out of the graph:** files your `.gitignore` ignores; folders whose name starts with a dot; `target`,
  `node_modules`, `dist`, `build`, `out`, `vendor`, `venv`, `__pycache__`, `.tox`, `.mypy_cache`, `.gradle`, `bin`, `obj`
  and `coverage`; and anything listed in a `.footnoteignore` file at the project root (`.gitignore` syntax). Run
  `footnote code-index` again after changing it.

## Ask your agent

The agent uses one tool, `footnote_code`, with an `op`:

| Question | `op` | By hand |
|---|---|---|
| Where is this symbol, who calls it, what does it call? | `symbol` | `footnote code <name>` |
| What breaks if I change it, or my pending diff? | `impact` | `footnote code-impact <name>` or `footnote code-impact --diff` |
| Read a symbol or file through the graph | `read` | |
| What is in this file? | `outline` | |
| How is the project organised? | `map` | `footnote code-map` |
| What does it read and write (files, config, environment variables, tables, routes)? | `io` | `footnote code-io` |
| Which calls could not be linked? | `unresolved` | `footnote code-unresolved <file or function>` |
| Which libraries does it use? | `stack` | |
| Plan a rename, move or split | `refactor` (plan only) | `footnote code-refactor` |

`footnote code-impact` shows the callers up to a depth (3 by default), the tests that reach the symbol, the files and
blocks affected, and any decisions or fixes in [Footnote Memory](Memory.md) tied to them. Before an agent's edit tool
runs, Footnote also adds one line per touched definition, such as the number of callers and a radius of low, medium or
high. `footnote grep <pattern>` is a fast search that names the enclosing symbol of each match, and `footnote readiness` grades a folder across eight areas and five maturity levels with `file:line` evidence and concrete fixes (no model or network calls).

Each answer says when the graph was built and lists any file it does not show yet.

### High-stakes edits in diffs

`footnote code-impact --diff` (and `footnote_code` with `op: "impact"` on a diff) also checks changed files, untracked
files, changed symbols, and cross-crate callers for hard-to-undo edits. When a diff matches one or more categories, the
response sets `"needs_plan_review": true`, adds `"counts.high_stakes"`, and returns bounded entries in `"high_stakes"`,
each carrying `"notice": "needs plan review"`, a short `"reason"`, and the matched `"paths"` and `"symbols"`.

Six categories are enabled by default (pure test paths such as `tests/**`, `*_test.*`, and `*.test.*` are excluded from
default triggers):

- `storage_schema`: migration or schema paths (`*migration*`, `*schema*`, `*.sql`) and diff hunks or symbols touching
  SQL DDL or schema versions (`CREATE TABLE`, `ALTER TABLE`, `DROP TABLE`, `PRAGMA user_version`, `schema_version`,
  `migrate`).
- `cross_crate_public_api`: changed symbols called from another crate or package in the impact graph.
- `wire_or_disk_format`: paths or symbols matching protocol, wire, manifest, on-disk format, or version constants
  (`*protocol*`, `*wire*`, `*manifest*`, `*format*`, `FORMAT`, `SCHEMA_VERSION`, `WIRE_VERSION`, `PROTOCOL_VERSION`,
  `job_file`).
- `encryption`: paths under `crates/sqlcipher-rust/**` or paths/symbols dealing with encryption, ciphers, rekeying,
  key derivation, or keystores.
- `secret_handling`: paths or symbols handling secrets, tokens, credentials, passwords, OAuth, API keys, private keys,
  or signing keys.
- `data_deletion`: paths or symbols that delete, purge, wipe, truncate, shred, destroy, or uninstall data.

To tune these rules for a repository, add a `.footnote-impact.json` file at the project root. Use `high_stakes.add` to
define custom categories (or extend an existing category with extra path/symbol globs) and `high_stakes.remove` to
disable default categories or suppress matching paths and symbols:

```json
{
  "high_stakes": {
    "add": [
      {
        "category": "billing",
        "reason": "billing math requires plan review",
        "paths": ["src/billing/**"],
        "symbols": ["compute_fee*"]
      }
    ],
    "remove": {
      "categories": ["data_deletion"],
      "paths": ["src/generated/**"],
      "symbols": ["delete_temp_*"]
    }
  }
}
```

## Keeping the graph current

After an agent edits a file, and before each code query, Footnote re-reads the files that changed. A one-file update runs
in the background and takes well under two seconds. If more than 32 files changed, the answer says the graph is out of
date and updates it in the background. Run `footnote code-sync` to force an update, or `footnote code-index` for a full
rebuild (which also restores compiler precision for re-parsed files). Set `FOOTNOTE_CODE_AUTOSYNC=0` to turn the
automatic updates off. Run `footnote install` again so the edit hook is registered.

## How good are the links

Call links are what an agent relies on, so they are measured against a compiler where one exists. The figures below are
copied from [BENCHMARKS.md](../../BENCHMARKS.md), measured on 18 to 24 November 2026. Every one has a caveat there.

| Language | Measured | Source |
|---|---|---|
| Rust | 28 of 7,707 held-out links conflict with `rust-analyzer` (0.4%), over 15 projects. Recall against the compiler is 0.04 to 0.20 per project. | C1 |
| TypeScript | Analyzed precision 0.934, recall 0.581 (default tier). | C6 |
| Python | Analyzed precision 0.865, recall 0.455 (default tier). | C6 |
| TypeScript and Python together | 6 of 13,449 held-out comparable links conflict with the compiler (0.04%). | C2 |
| Java | Precision 1.00, recall 0.70 to 0.85, against `javac`, on three projects (`gson`, `jsoup`, `commons-lang`). | C3 |
| JavaScript | No separate figure. | |
| Go | No measured figure. | |
| C | Precision 0.97, recall 0.98 on `lua`; precision 0.89, recall 0.89 on `zlib`; held out, `curl`: precision 0.97, recall 0.84 (strict figures, against a `clang` key; a function-like macro is a link target that the key does not hold). | COD-18 |
| COBOL | Precision 0.98, recall 0.94 on `CardDemo`; precision 1.00, recall 0.91 on `CICS GenApp`; held out, `cobol-programming-course`: precision 1.00, recall 1.00 on 38 edges (strict figures, against a GnuCOBOL cross-reference key; `PERFORM`, `GO TO` and `CALL 'literal'` only). `COPY` and `EXEC SQL INCLUDE` link to the copybook file, so the callers of a copybook are the programs that include it: precision 1.00, recall 1.00 on `CardDemo` (248 file pairs) and `CICS GenApp` (35), against the GnuCOBOL preprocessor; a name with no file is listed as unresolved. | COD-19, COD-20 |

Where recall is measured it is well below precision, so a missing caller is possible: an empty list of callers is not
proof that there are none. `footnote code-unresolved` lists the calls that were not linked. The benchmark labels "conflict rate" (C1, C2) and
"analyzed precision and recall" (C6) as different measures: do not compare them.

On a fixed suite of 8 pre-edit tasks (Rust, TypeScript and Python), reading through the graph cut read and search
tokens by 93.5% and the turns before the first edit by 63.0%, with the same answers (`LEAN-C1`; a deterministic fixture,
not a trial with live models).

## Turning it off

`footnote config set code.enabled false` removes `footnote_code` from your agent's tools and keeps your graphs.
