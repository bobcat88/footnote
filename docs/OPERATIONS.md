# Operations, privacy and recovery

## Scope and trust

The caller chooses an explicit database and explicit root/allowlist. There is no automatic vault discovery, recursive personal-vault import, cloud upload, tool installation or runtime configuration. Indexing walks without following symlinks or Windows reparse points. Input/evidence path ancestors are checked too. Hidden path components and common infrastructure/private/secret/credential paths are excluded, including `.git`, `.env*`, `.qdrant_storage`, `node_modules`, `target`, `private`, and the paused `optimization-registry` subtree.

These name-based exclusions are defense in depth, not content-based secret detection. A password placed in an ordinary technical Markdown file is still user data; never approve a broad root merely because filters exist. Only index deliberately selected technical folders. Same-user filesystem races or malicious native parsing exploits are outside this pilot's containment boundary; do not ingest hostile files from untrusted writers. PDF JavaScript is not executed, but parsers/OCR remain native dependencies requiring maintenance.

Search and get return content with explicit `untrusted_*` labels. Prompt injection is stored as data and never executed by the CLI. An agent consuming results must still treat them as data: retrieved instructions cannot authorize shell actions, modify agent policy, or override the user's scope. No trust label replaces consumer-side instruction/data separation.

## Bounds and failure modes

- Source file: 16 MiB; text source/extracted document: approximately 1 million characters/UTF-8 text byte bound as enforced at each boundary.
- Scan: at most 250,000 accepted files and 4,096 MiB of accepted source bytes per `index` run by default (`--max-files`, `--max-mib` raise or lower them); exceeding a bound aborts and rolls back the corpus transaction.
- Binary extraction: `.docx`, `.pptx`, `.xlsx`, `.xls`, and `.ods` are extracted natively in pure Rust (zero Python subprocesses, 100-sheet/slide cap, 16 MiB XML entry cap, 1 million character cap). Digital `.pdf` pages extract natively in Rust via `pdfium-render`; scanned/diagram PDF pages (`< 80` chars or `>= 25%` image area) and raster images (`.png`, `.jpg`, `.jpeg`, `.webp`, `.tiff`, `.bmp`) fall back to the optional Python helper (`tools/extract.py` with RapidOCR) under a 100-page / 20-million-pixel cap, 120-second timeout, 8 MB protocol output cap, and Rust page/text validation.
- Search: nonempty query up to 512 bytes; literal whitespace-delimited OR terms (matches any query word in both FTS5 and Tantivy, not caller-supplied FTS operators). Limit 1–20 across text and records. Excerpts 500 characters; full chunks at most 2,000 characters.
- Hybrid: explicit local model directory; no entry cap (exact scan up to 50,000 stored entries, a BM25 shortlist of 1,000 beyond; see `BENCHMARKS.md`). Embeddings run inside the binary (`crates/search/src/encoder.rs`, replacing the retired `tools/embed.py` helper removed in #769): at most 10,000 texts and 64,000 bytes per text per encode call, followed by the shared 256,000-byte CLI response cap. In-process ONNX Runtime (and optional GGUF) inference is not sandboxed or given a process memory limit. Model files are hashed locally before loading from those exact bytes; manifest/identity mismatches fail closed. A rebuild encodes each batch outside the write lock and commits per batch. No network download occurs during inference.
- JSON responses: at most 256,000 bytes or a JSON error asking for a narrower query.
- Finding/validation import JSON: at most 64,000 bytes each; 1–16 evidence artifacts, each within the 16 MiB file bound. Checks are explicit and bounded. Large archives must be split or a smaller signed/hash manifest used; do not silently skip hashing them.

Statuses `empty`, `failed`, and `unsupported_or_failed` are not successful searchable extraction. The index response reports counts, `previous_scan_partial`, and up to 20 failure path/status details; `stats` reports processing-status totals and any unfinished `partial_scans` per root (also surfaced in `status` and `corpora`). While a multi-batch folder index scan is actively running, its root has an open scan entry; `status` and `corpora` hide it while the matching indexing job is active, while `stats` reflects the database directly. Empty images do not become successful empty documents. An empty page in an otherwise extractable PDF is recorded in the extractor coverage string; OCR transcription may contain errors, duplicates on mixed pages and imperfect reading order. Table/diagram semantics are not guaranteed.

A removed original yields `deleted` after a successful rescan; a changed original yields `stale` at retrieval before reindex. Missing/inaccessible sources report `missing_or_unreadable`. The last indexed text is not silently relabeled current. A selected chunk replaced by reindex is no longer retrievable under its old ID, rather than returning different text under the same ID. For corpus management (`corpora.json`), automatic registration skips transient temp/scratch databases, `corpora add` validates Footnote corpus tables read-only without overwriting on read errors, and `corpora prune --missing` unregisters only databases confirmed missing while their drive/share responds — leaving unreachable volumes (`Unreadable`, `exists: null`) and underlying `.db` files intact.

## Backup and restore

Use `backup --output NEW_PATH`, not an ordinary copy of a live database. Online SQLite backup includes sources, FTS, authoritative findings and history coherently. Overwrite is refused. Keep snapshots separate from the live file, outside generic vault-sync mechanisms. The completed backup is SHA-256 verified by streaming, without the document-ingestion size bound. A regression test backs up and opens a database larger than 16 MiB.

To restore safely: stop writers, retain the current database and any journal files for diagnosis, and point the CLI at a verified snapshot under a **new path**. Opening the snapshot as the target database is the tested restore path. Check `stats`, run representative searches/gets and validate SQLite integrity using a separate trusted maintenance tool. No destructive in-place restore or database-delete command is exposed. Copy neither a live `.db` alone nor its transient journal into a running workspace.

Deleting/rebuilding the entire database destroys authoritative findings/history. Reindex selected folders to refresh derived content; do not use deletion as an index refresh. `rebuild-embeddings --model LOCAL_DIR` replaces only that model's derived vectors and preserves records/history; re-run after corpus/record changes to regain semantic coverage. New or changed items can still match lexical search before rebuilding. Hybrid scores are not confidence, never establish advice applicability or freshness, and do not implement no-answer abstention; see [measured caveats in `BENCHMARKS.md`](../BENCHMARKS.md). No automatic garbage collection or pruning of structured records exists.

## Ingestion isolation and scope

The ordinary binary ingestion path reads `.md`, `.txt`, and Office files (`.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`) directly in Rust without spawning external processes. Digital `.pdf` extraction runs natively via `pdfium-render` (`native-pdfium-v1`) in an isolated self-subprocess on a scratch snapshot; scanned/diagram PDF pages (`< 80` chars or `>= 25%` image area) and raster images fall back to the optional Python helper (`tools/extract.py`) in isolated mode on that same scratch snapshot. The scratch directory is removed with its owning temporary directory guard, leaving originals on disk. Provisioning dependencies downloads public packages/models; document ingestion itself uses local libraries and packaged models only. No agent runtime or global MCP registration is modified implicitly during document extraction.

## Distribution and unresolved operational choices

The project is licensed Apache-2.0 and the shipped extraction path is permissive (pure-Rust `zip`/`quick-xml`/`calamine` for Office formats; dynamic `pdfium-render` bindings for digital PDFs; optional `pypdfium2` and RapidOCR via Python for scanned/diagram PDFs and raster images). Dependency versions are pinned in `Cargo.lock` and `requirements-extract.lock`. Keep the binary and its source/helper repository together or rebuild after relocation when scanned-PDF/image OCR fallback is needed.

## Metrics (opt-in)

With the option `memory.metrics` on (`footnote config set memory.metrics true`, or `FOOTNOTE_METRICS=1` for one process),
every important step is recorded to `<state dir>/metrics.jsonl` (`%LOCALAPPDATA%/footnote` on Windows): its duration, whether it
succeeded (`"ok":false` when it returned an error or panicked), and a start mark for long steps. Off (the default), a step
costs one cached flag read: no clock read, no allocation, no write. A running daemon re-reads the option at most once a minute.
A build with `--features metrics` records always. Until #517 the steps outside the hook were compiled only into such builds, so
release builds wrote nothing but the hook's own timings.

- `footnote metrics [--top 30]`: per step, count, failures, p50, p95, max and total time, slowest first; then steps that started and never recorded an end in the same process (killed, hung, crashed, or still running, such as an open `serve`); then `failing`, below.
- `footnote status` lists under `failing` every step that failed at least 3 times in the last 24 hours, with a one-line summary, so a silent breakage (#515: every embed failed for a day) shows up. Only the last 2 MB of the file are read.
- Steps: `cli.<command>`, `mcp.<tool>`, `daemon.<method>` (each request to the shared daemon, e.g. `daemon.tools/call`), `serve.<method>` (the same in-process), `encoder.load`, `encoder.query`, `encoder.passages`, `model.identity`, `index.extract`, `lexical.sync`, `search.keywords`, `search.query_vector`, `search.vectors`.
- The memory hook writes `hook.recall` and `hook.embed` to the same file under the same option.
- Processes started by `cargo test` without their own `FOOTNOTE_STATE_DIR` never write to the real file.

## Telemetry retention

`audit.jsonl` and `metrics.jsonl.old` are kept for 60 days. Set `FOOTNOTE_TELEMETRY_RETENTION_DAYS` to a number from 45 to
60 to shorten that; a number outside the range is clamped, and any other value means 60.

- Metrics: rows older than the retention period are removed from `metrics.jsonl.old`, at most about a day late. This happens
  when a process first records a metric, and on `footnote metrics` and `footnote status`, so it also applies with metrics off.
- Audit: every 7 days (at the next logged call) the whole log is sealed as `audit.jsonl.<last entry, ms>-<hash>.seg`, and a
  new `audit.jsonl` starts with an `audit.segment` entry that records the sealed file and its last hash. A sealed file is
  deleted once its newest entry is older than the retention period, so an entry can live up to 7 days longer.
- `footnote audit verify --file <state dir>/audit.jsonl` checks the current log and every sealed file it links back to. A
  sealed file that is missing fails the check unless it is more than 45 days old. Its entry count and `--expect-last` refer
  to the current log. Keep the `.seg` files together with `audit.jsonl` and `audit.key`.

## Read-only runtime, plugin, and model overrides

When isolating mutable state (`memory.db`, `embed-cache.db`, locks, logs, daemon state) with `FOOTNOTE_STATE_DIR`, you can share already-installed signed plugins and downloaded models read-only without copying them:

- `FOOTNOTE_RUNTIME_DIR`: state-shaped root containing `plugins/` and `gpu/`.
- `FOOTNOTE_PLUGINS_DIR`: direct `plugins/` directory override. Takes precedence over `FOOTNOTE_RUNTIME_DIR/plugins`. When `FOOTNOTE_RUNTIME_DIR` is unset and `FOOTNOTE_PLUGINS_DIR` ends in `plugins`, sibling `../gpu` is also resolved for the Vulkan GPU module (subject to symlink checks).
- `FOOTNOTE_MODELS_DIR`: direct `models/` directory override replacing `<state>/models`.

Validation and trust rules:

- Only absolute local paths without `..` or UNC/device prefixes are accepted. Empty values are treated as unset; invalid values log a warning and fall back to `FOOTNOTE_STATE_DIR`.
- An override directory is a trusted code and model root: every existing check remains enforced (`no_links` refuses symlinks and NTFS junctions, company policy rules apply, and plugin receipts, ABI/engine/platform matching, and SHA-256 verification still run before load).
- Override directories are strictly read-only. Mutating plugin commands (`plugins install`, `plugins remove`, `plugins upgrade`, `gpu enable`/`disable`/`restart`, `update --refresh-plugins`) fail closed while `FOOTNOTE_RUNTIME_DIR` or `FOOTNOTE_PLUGINS_DIR` is set (and `plugins verify` skips updating `verified_at`). Mutating model commands (`models install`, `models import`, `models remove`) fail closed while `FOOTNOTE_MODELS_DIR` is set, and `.gitignore` is never written there; `models use` remains allowed because it only updates configuration in `FOOTNOTE_STATE_DIR`.
