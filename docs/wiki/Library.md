# Footnote Library

Use this page to make your notes, documents and library documentation searchable by your agent. Footnote Library
indexes them on your machine and returns each hit with its file, line, SHA-256 and whether the file has changed since.
Agents can only read your documents, never write to them.

## Before you start

Search works with keywords alone. For search by meaning, install the two local models once (about 200 MB, checked
against pinned SHA-256 hashes). This is one of the few commands that uses the network:

```bash
footnote models install bekko-a8m gte-small
footnote models use bekko-a8m gte-small
```

## Add a folder of notes or documents

```bash
footnote corpora index ~/notes          # index the folder offline and register it
footnote corpora index ~/notes --no-embed   # keywords only, skip the background embedding
```

- The folder is searchable by keywords as soon as the index is built. Embeddings follow in the background.
- Supported files: Markdown, text, Office documents (`.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`) and PDFs. Scanned PDFs
  and images (`.png`, `.jpg`, `.jpeg`, `.webp`, `.tiff`, `.bmp`) are read by an optional Python OCR helper, if present.
- Left out: hidden folders, `.git`, `.env*`, `node_modules`, `target`, `private` and common secret or credential paths.
  Symlinks are not followed. These are name filters, not secret detection: index only folders you chose on purpose.
- Limits: 16 MiB per source file, and a run stops and rolls back past 250,000 files or 4,096 MiB. A file over 16 MiB, or one that cannot be read, fails alone and is listed in `failures`; the rest still index. A folder the scan cannot enter is skipped (counted in `skipped`) and its known files are kept.
- Indexed folders are stored under `<state>/corpora/` (`library.corpora_dir` changes that).

For an existing database, use `footnote --db <path> index --root <folder> --allow <folder>` instead, then
`footnote --db <path> rebuild-embeddings --model <model folder>`. The Launcher has an **Index local folder** button and a
read-only **Import** for `.db` and `.fnbundle` files: see [Launcher](Launcher.md).
Installed bundles are searchable by keyword even when their embeddings use a different model. Footnote discards those embeddings before publishing the local copy.

## Add library documentation

```bash
footnote docs add https://flask.palletsprojects.com/en/stable/ --site flask
footnote docs list                     # cached sites: keyword-only, embedding n/m or ready
```

A site is crawled once per machine and shared by every project. The crawl respects `robots.txt`: a missing file (404) allows the crawl, but if the server
answers 429, 5xx or times out after three tries, the crawl stops with an error instead of running unrestricted. Use `--version` to
keep several versions, `--max-pages` to change the 1,000-page cap and `--from <folder>` to index a folder of Markdown
files instead of crawling.

After you index a project's code (see [Footnote Code](Code.md)), Footnote can offer to fetch the documentation of the
libraries the project uses. It asks once per project and fetches nothing until you agree
(`footnote docs auto <project> --yes`, or `--no`). `footnote config set library.auto_docs false` turns the offer off.
Each library's docs are stored under a name that includes its ecosystem (`docsrs-uuid` for the Rust crate, `uuid-npm` for the npm package), so a crate and a package with the same name keep separate docs. Docs that an earlier version stored under the bare name still count for a name that only one ecosystem uses.

## Keep it current

| What | How |
|---|---|
| A local folder | Run `footnote corpora index <folder>` again. Files whose size and timestamps are unchanged are skipped, and about 1 in 16 are re-checked each time. Add `--rehash` to read and hash every file (after a sync tool restored old modification times). |
| Cached web docs | `footnote docs refresh` (one site, or all): a conditional request per page, then only changed pages are re-indexed. |
| Old doc versions | `footnote docs prune` keeps only the newest version of each site. |
| Gone registrations | `footnote corpora prune --missing --dry-run`, then without `--dry-run`. Unplugged drives are kept, and database files stay on disk. |

A hit says `current` when the file still matches what was indexed and `stale` when it changed since. A file removed
from the folder shows as `deleted` after the next successful index run.

## Search from your agent

The agent searches with `footnote_recall`; add `all: true` to search Memory, every Library corpus and the code graph in
one call. It reads a full passage with `footnote_get` and the id from a hit. You can do the same by hand:

```bash
footnote find "wal checkpoint stalls"   # Memory, Library and Code together
footnote --db ~/notes.db search "wal checkpoint" --limit 8
```

When cached docs have no strong match, `footnote find` and `footnote_recall` with `all: true` can fetch up to 3 pages
from an already cached docs site. The query text is never sent. To keep Library fully offline, see
[Privacy and data](Privacy-and-data.md).

## Models and languages

| Model pair | Languages | Licence | Size |
|---|---|---|---|
| `bekko-a8m` + `gte-small` (default) | English, French and mixed | MIT | 199.2 MB |
| `jina-v5-nano` (optional) | French and mixed | CC-BY-NC-4.0, non-commercial only | 232.9 MB |

Search also works without any model: keyword search handles English and French (it strips French elision prefixes
before stemming). `footnote models recommend --language fr` suggests models for your machine, and
[the model guide](../MODELS.md) lists the choices by licence, hardware and language.

Measured retrieval quality of the default pair (nDCG@10, official test splits):

| Corpus | Language | nDCG@10 |
|---|---|---:|
| SciFact (300 queries) | English | 0.747 (published BM25 0.665) |
| NFCorpus (323 queries) | English | 0.368 (published BM25 0.325) |
| Alloprof (2,316 queries) | French | 0.473 |
| Syntec (100 queries) | French | 0.795 |
| Mixed English and French (3,039 queries) | Both | 0.489 |

Building the index is slower than keyword-only tools, because two models run on your CPU. An optional Vulkan GPU add-on
speeds up bulk embedding (`footnote gpu enable`; it downloads a file). Sources, dates and caveats:
[BENCHMARKS.md](../../BENCHMARKS.md).

## Turning it off

`footnote config set library.enabled false` removes the Library tools from your agent and keeps your indexes.
`footnote config set library.crawler_enabled false` blocks every documentation download and keeps local search working.
