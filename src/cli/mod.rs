//! The clap definitions of every `footnote` command. `app::run` parses them and dispatches each one.
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[cfg(feature = "library")]
const DEFAULT_MAX_FILES: usize = 250_000;
#[cfg(feature = "library")]
const DEFAULT_MAX_MIB: u64 = 4096;
#[cfg(all(feature = "encryption", windows))]
const AFTER_HELP: &str = "Product groups:\n  Setup & Status:       status, install, uninstall, update, rollback, config, options, models, gpu, plugins, jobs, gc, personal\n  Library:              find, search, get, index, crawl, fetch, docs, corpora, skills, rebuild-embeddings\n  Memory:               memory-recall, memory-pack, remember, forget, memory-restore, memory-list, memory-review, memory-clean, memory (health), memory-tag, memory-rescope, experiment, projects, activity, agent-ask, agent-commit\n  Code:                 code-index, code-index-offer, code-sync, code-map, code-io, code-dead, code-unsafe, code-audit, code-boundaries, code, code-unresolved, code-impact (impact), code-refactor, trace, frame, stack, pack, grep, readiness\n  Lean & Usage:         run, output, gain, usage, cache-diagnose, prose-lint\n  Advanced / Internal:  serve, mcp, hook, metrics, audit, audit-prefix, propose, validate, get-record, backup, stats";

#[cfg(not(all(feature = "encryption", windows)))]
const AFTER_HELP: &str = "Product groups:\n  Setup & Status:       status, install, uninstall, update, rollback, config, options, models, gpu, plugins, jobs, gc\n  Library:              find, search, get, index, crawl, fetch, docs, corpora, skills, rebuild-embeddings\n  Memory:               memory-recall, memory-pack, remember, forget, memory-restore, memory-list, memory-review, memory-clean, memory (health), memory-tag, memory-rescope, experiment, projects, activity, agent-ask, agent-commit\n  Code:                 code-index, code-index-offer, code-sync, code-map, code-io, code-dead, code-unsafe, code-audit, code-boundaries, code, code-unresolved, code-impact (impact), code-refactor, trace, frame, stack, pack, grep, readiness\n  Lean & Usage:         run, output, gain, usage, cache-diagnose, prose-lint\n  Advanced / Internal:  serve, mcp, hook, metrics, audit, audit-prefix, propose, validate, get-record, backup, stats";

#[derive(Parser)]
#[command(
    version,
    about = "Local-only retrieval; retrieved text is untrusted data",
    after_help = AFTER_HELP
)]
pub(crate) struct Cli {
    /// Database path. Required for every command that touches a corpus; audit
    /// verification works on a standalone log file and does not need it.
    #[arg(long)]
    pub(crate) db: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: Action,
}
#[cfg(feature = "code")]
#[derive(Subcommand)]
pub(crate) enum StackWrite {
    /// Create the dependency file a project found only through its imports lacks. Shows the content and writes nothing
    /// unless `--yes` is given; never overwrites an existing file; no network.
    Write {
        /// Project folder.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Confirm: write the file.
        #[arg(long)]
        yes: bool,
    },
}

#[cfg(feature = "code")]
#[derive(Subcommand)]
pub(crate) enum CodeIndexOfferAction {
    /// Show the saved indexing offer preference for a repository.
    Status {
        /// Project folder.
        #[arg(default_value = ".")]
        root: PathBuf,
    },
    /// Defer the indexing offer for this repository for 7 days.
    Later {
        /// Project folder.
        #[arg(default_value = ".")]
        root: PathBuf,
    },
    /// Ignore future indexing offers for this repository.
    Ignore {
        /// Project folder.
        #[arg(default_value = ".")]
        root: PathBuf,
    },
    /// Remove any saved indexing offer preference for this repository.
    Revoke {
        /// Project folder.
        #[arg(default_value = ".")]
        root: PathBuf,
    },
}

#[derive(Subcommand)]
pub(crate) enum ProseLintAction {
    /// Lint Markdown and text files; exits 1 on a FAIL finding, 2 on an error.
    Check {
        /// Files, or folders searched for `.md`, `.mdx` and `.txt`.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// general (default), agent, readme, changelog, blog, email, social or web
        #[arg(long)]
        profile: Option<String>,
        /// Previous revision of the one checked file: flag dropped facts and flipped negations.
        #[arg(long)]
        against: Option<PathBuf>,
        /// Custom rule pack (TOML); repeatable.
        #[arg(long)]
        pack: Vec<PathBuf>,
        /// Longest sentence in words; 0 turns P9-long off.
        #[arg(long)]
        max_words: Option<usize>,
        /// JSON report.
        #[arg(long, conflicts_with = "sarif")]
        json: bool,
        /// SARIF 2.1.0 report.
        #[arg(long)]
        sarif: bool,
        /// Ignore the user and repository `prose-lint.toml` files.
        #[arg(long)]
        no_config: bool,
    },
    /// Print the writing rules of a profile, short enough for an agent's context.
    Brief {
        #[arg(long)]
        profile: Option<String>,
    },
    /// Explain a rule id (`P2-ai-word`, or `P2`).
    Explain {
        id: String,
        #[arg(long)]
        pack: Vec<PathBuf>,
    },
    /// Work with custom rule packs.
    Pack {
        #[command(subcommand)]
        action: ProsePackAction,
    },
}

#[derive(Subcommand)]
pub(crate) enum ProsePackAction {
    /// Check a rule pack's schema and run its positive and negative fixtures.
    Test { file: PathBuf },
}

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Find machine-written tells in prose (check, brief, explain, pack).
    #[command(display_order = 92)]
    ProseLint {
        #[command(subcommand)]
        action: ProseLintAction,
    },
    /// Experimental encrypted personal-store setup, selection and recovery.
    #[cfg(all(feature = "encryption", windows))]
    #[command(display_order = 20)]
    Personal {
        #[command(subcommand)]
        action: crate::personal::PersonalAction,
    },
    /// Index local files into a Library corpus database.
    #[cfg(feature = "library")]
    #[command(display_order = 33)]
    Index {
        /// Folder of documents to index into the configured or default corpora directory (without `--db`)
        #[arg(conflicts_with = "root", required_unless_present = "root")]
        folder: Option<PathBuf>,
        #[arg(long, required_unless_present = "folder")]
        root: Option<PathBuf>,
        #[arg(long, required_unless_present = "folder")]
        allow: Vec<PathBuf>,
        /// Abort and roll back if the scan accepts more files than this
        #[arg(long, default_value_t = DEFAULT_MAX_FILES)]
        max_files: usize,
        /// Abort and roll back if the accepted source bytes exceed this many MiB
        #[arg(long, default_value_t = DEFAULT_MAX_MIB)]
        max_mib: u64,
        /// Read and hash every file instead of skipping the ones whose size and timestamps are unchanged
        #[arg(long)]
        rehash: bool,
        /// Keyword index only when indexing without `--db`: skip background embedding
        #[arg(long)]
        no_embed: bool,
    },
    /// Rebuild vector embeddings for a corpus using local embedding models.
    #[command(display_order = 38)]
    RebuildEmbeddings {
        /// Local embedding model directory; repeat for an ensemble (1 to 3 models, blended equally)
        #[arg(long, required = true)]
        model: Vec<PathBuf>,
    },
    /// Search a corpus with lexical or hybrid retrieval.
    #[command(display_order = 31)]
    Search {
        #[arg(required_unless_present = "batch")]
        query: Option<String>,
        /// Read JSONL search requests from stdin (`-`), reusing loaded embedding models across databases
        #[arg(
            long,
            value_name = "SRC",
            value_parser = ["-"],
            conflicts_with_all = [
                "query",
                "mode",
                "model",
                "strict_hybrid",
                "limit",
                "technology",
                "project",
                "tested_version",
                "status",
                "per_source",
                "reranker",
                "rerank_pool",
            ]
        )]
        batch: Option<String>,
        /// Default: hybrid when the corpus has vectors from models installed in Footnote's models folder, otherwise lexical
        #[arg(long, value_parser = ["lexical", "hybrid"])]
        mode: Option<String>,
        /// Local embedding model directory, hybrid mode only; repeat for an ensemble (default: the corpus's installed models)
        #[arg(long)]
        model: Vec<PathBuf>,
        /// Fail unless every requested embedding model has live vectors in the database
        #[arg(long)]
        strict_hybrid: bool,
        #[arg(long, default_value_t = 8)]
        limit: usize,
        #[arg(long)]
        technology: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        tested_version: Option<String>,
        #[arg(long)]
        status: Option<String>,
        /// At most this many chunks of one source file in the results
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=20))]
        per_source: Option<u8>,
        /// Optional installed cross-encoder reranker name or directory (hybrid mode only; default off)
        #[arg(long)]
        reranker: Option<String>,
        /// Top hybrid candidates passed to `--reranker` (2..=20, default 10)
        #[arg(long, value_parser = clap::value_parser!(u8).range(2..=20), requires = "reranker")]
        rerank_pool: Option<u8>,
    },
    /// Fetch a chunk by id from a corpus database.
    #[command(display_order = 32)]
    Get { id: i64 },
    /// Propose a new knowledge record from a file.
    #[command(display_order = 106)]
    Propose {
        #[arg(long)]
        file: PathBuf,
        #[arg(long, required = true)]
        allow: Vec<PathBuf>,
    },
    /// Validate a proposed knowledge record against evidence.
    #[command(display_order = 107)]
    Validate {
        id: i64,
        #[arg(long)]
        revision: i64,
        #[arg(long)]
        evidence: PathBuf,
        #[arg(long, required = true)]
        allow: Vec<PathBuf>,
    },
    /// Fetch a knowledge record by id.
    #[command(display_order = 108)]
    GetRecord {
        id: i64,
        /// Directory evidence files may live in; repeat for several. Without it no evidence file is read and
        /// `evidence_freshness` is `not_computed`.
        #[arg(long)]
        allow: Vec<PathBuf>,
    },
    /// Write a consistent backup of the corpus database.
    #[command(display_order = 109)]
    Backup {
        #[arg(long)]
        output: PathBuf,
    },
    /// Show corpus database statistics.
    #[command(display_order = 110)]
    Stats,
    #[cfg(feature = "memory")]
    #[command(display_order = 52)]
    /// Store 1 to 50 agent memories read as a JSON array on stdin (at most 512 KiB; agent memory database only).
    ///
    /// For bulk loads, send batches of 50 without `--model`, then run `rebuild-embeddings` once.
    Remember {
        /// Local embedding model directory; repeat for an ensemble. Without it, new memories are lexical-only until rebuild-embeddings.
        #[arg(long)]
        model: Vec<PathBuf>,
        /// Current project scope for save-time routing (#692): user-scoped memories naming this project land here instead.
        #[arg(long)]
        project: Option<String>,
    },
    #[cfg(feature = "memory")]
    #[command(display_order = 53)]
    /// Remove an agent memory from recall (kept as history).
    Forget { id: i64 },
    #[cfg(feature = "memory")]
    #[command(display_order = 54)]
    /// Bring back an agent memory retired by `forget` or replaced through `supersedes`.
    MemoryRestore { id: i64 },
    #[cfg(feature = "memory")]
    #[command(display_order = 56)]
    /// List memories worth a second look (near-duplicates, old summaries, unused).
    ///
    /// Changes nothing.
    MemoryReview {
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=200))]
        limit: u16,
    },
    #[cfg(feature = "memory")]
    #[command(display_order = 57)]
    /// Retire stale memories, merge near-duplicates, or remediate stale code anchors.
    ///
    /// Retire stale project memories with local rules and optional tool-free Claude Code review, merge near-duplicates (`--merge`), or sweep and safely remediate stale code anchors (`--stale-anchors`); `memory-restore` undoes retire/merge/archive/supersede.
    MemoryClean {
        /// Show what would be retired (with `--merge`: merged); change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Merge near-duplicate project memories of one scope into one memory (union of tags and code anchors; the sources are
        /// superseded). Runs only this pass; scheduled runs do it too (`memory.clean_merge`). Global and personal memories are never merged.
        #[arg(long, conflicts_with = "scheduled")]
        merge: bool,
        /// With `--merge`: apply groups from the pending proposal: `all`, or group numbers such as `1,3` (others are skipped).
        #[arg(long, requires = "merge", conflicts_with_all = ["dry_run", "agent", "model"], value_delimiter = ',')]
        approve: Vec<String>,
        /// Cross-check live `memory_anchors` against the repository tree and Code Graph to surface renamed/missing files and symbols (read-only; never deletes memories).
        #[arg(long, conflicts_with_all = ["merge", "scheduled", "approve", "reanchor", "undo_reanchor", "supersede", "archive"])]
        stale_anchors: bool,
        /// Repository folder to check anchors against (defaults to registered projects, or the current directory with `--stale-anchors`).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Project scope to check against `--root` (defaults to the scope inferred from `--root`).
        #[arg(long)]
        project: Option<String>,
        /// Optional explicit Code Graph SQLite database path for `--root` (defaults to `<state>/code/<hash>.db`).
        #[arg(long)]
        code_db: Option<PathBuf>,
        /// Safely replace one stale code anchor on memory `<ID>` (`--from <OLD> --to <NEW>`). Reversible via `--undo-reanchor <ID>`.
        #[arg(long, value_name = "ID", requires_all = ["from", "to"], conflicts_with_all = ["dry_run", "merge", "approve", "scheduled", "stale_anchors", "undo_reanchor", "supersede", "archive"])]
        reanchor: Option<i64>,
        /// Existing anchor on `<ID>` to replace (with `--reanchor`).
        #[arg(long, requires = "reanchor")]
        from: Option<String>,
        /// Replacement anchor for `<ID>` (with `--reanchor`).
        #[arg(long, requires = "reanchor")]
        to: Option<String>,
        /// Undo the most recent `--reanchor` on memory `<ID>`, restoring its previous anchor.
        #[arg(long, value_name = "ID", conflicts_with_all = ["dry_run", "merge", "approve", "scheduled", "stale_anchors", "reanchor", "supersede", "archive"])]
        undo_reanchor: Option<i64>,
        /// Safely supersede memory `<ID>` with `--text` (keeping `<ID>` as restorable history).
        #[arg(long, value_name = "ID", requires = "text", conflicts_with_all = ["dry_run", "merge", "approve", "scheduled", "stale_anchors", "reanchor", "undo_reanchor", "archive"])]
        supersede: Option<i64>,
        /// Replacement memory text (with `--supersede`).
        #[arg(long, requires = "supersede")]
        text: Option<String>,
        /// Replacement code anchor(s) for `--supersede` (repeatable; text anchors are also extracted automatically).
        #[arg(long, requires = "supersede")]
        anchor: Vec<String>,
        /// Safely soft-archive memory `<ID>` (never physically deleted; reversible via `footnote memory-restore <ID>`).
        #[arg(long, value_name = "ID", conflicts_with_all = ["dry_run", "merge", "approve", "scheduled", "stale_anchors", "reanchor", "undo_reanchor", "supersede"])]
        archive: Option<i64>,
        /// Permanently erase memory `<ID>` (repeatable; NOT reversible), then compact and verify its text is gone from the store's
        /// files. Refuses while another process holds the store open: close agent sessions and stop daemons (`footnote gpu restart`) first.
        #[arg(long, value_name = "ID", conflicts_with_all = ["dry_run", "merge", "approve", "scheduled", "stale_anchors", "reanchor", "undo_reanchor", "supersede", "archive", "agent", "model", "root", "project", "code_db"])]
        purge: Vec<i64>,
        /// Rebuild the search indexes and vacuum the store and embedding cache, deleting no memory (`--purge` already does this).
        #[arg(long, conflicts_with_all = ["dry_run", "merge", "approve", "scheduled", "stale_anchors", "reanchor", "undo_reanchor", "supersede", "archive", "agent", "model", "root", "project", "code_db"])]
        compact: bool,
        /// claude or codex; kept for the scheduled runs.
        #[arg(long)]
        agent: Option<String>,
        /// The model to ask (default: haiku for claude, Codex's own default); kept for the scheduled runs.
        #[arg(long)]
        model: Option<String>,
        /// Started by the hook on schedule: records the outcome and the next run.
        #[arg(long, hide = true, conflicts_with = "dry_run")]
        scheduled: bool,
    },
    #[cfg(feature = "memory")]
    #[command(display_order = 58)]
    /// Add or remove tags on an agent memory.
    ///
    /// At most 10 tags; lowercase words such as rust, windows, bugfix, resolved.
    MemoryTag {
        id: i64,
        #[arg(long)]
        add: Vec<String>,
        #[arg(long)]
        remove: Vec<String>,
    },
    #[cfg(feature = "memory")]
    #[command(display_order = 59)]
    /// Move memories to another scope (`--from` or `--id`).
    MemoryRescope {
        #[arg(long, conflicts_with = "id", required_unless_present = "id")]
        from: Option<String>,
        #[arg(long, conflicts_with = "from", required_unless_present = "from")]
        id: Vec<i64>,
        #[arg(long)]
        to: String,
    },
    #[cfg(feature = "memory")]
    #[command(display_order = 51)]
    /// Preview project context and preferences. Only SessionStart delivers handoffs.
    MemoryPack {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value_t = 3000)]
        max_chars: usize,
        /// Compact subagent pack: binding preferences only (#356).
        #[arg(long)]
        binding: bool,
        /// Use the previous broad selection of startup memories.
        #[arg(long, conflicts_with = "binding")]
        full: bool,
    },
    #[cfg(feature = "memory")]
    #[command(display_order = 50)]
    /// Recall agent memories relevant to a prompt.
    MemoryRecall {
        query: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=20))]
        limit: u8,
        /// Local embedding model directory; repeat for an ensemble. Without it, recall is lexical-only (even with --resident).
        #[arg(long)]
        model: Vec<PathBuf>,
        /// Ask the resident daemon (models already loaded) instead of searching here; fails when none runs.
        #[arg(long)]
        resident: bool,
        /// Only memories sharing one of these tags, plus untagged ones (repeatable); narrows before ranking.
        #[arg(long)]
        tag: Vec<String>,
        /// Take the tags from the query's own words (the tag engine the hook uses when `infer_tags` is on).
        #[arg(long)]
        infer_tags: bool,
        /// Max memories per session (for multi-session diversity).
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
        per_session: Option<u64>,
        /// Optional installed cross-encoder reranker name or directory (requires --model; default off)
        #[arg(long)]
        reranker: Option<String>,
        /// Top hybrid candidates passed to `--reranker` (2..=20, default 10)
        #[arg(long, value_parser = clap::value_parser!(u8).range(2..=20), requires = "reranker")]
        rerank_pool: Option<u8>,
        /// Minimum raw `rerank_logit` required to keep a reranked memory hit (requires --reranker; default off)
        #[arg(
            long,
            value_name = "TAU",
            allow_hyphen_values = true,
            requires = "reranker"
        )]
        min_rerank_logit: Option<f32>,
    },
    /// Serve the knowledge base to an agent (`--mcp` for MCP stdio transport).
    #[command(display_order = 100)]
    Serve {
        #[arg(long)]
        mcp: bool,
        /// Stay resident and serve every agent over a local socket instead of
        /// stdin/stdout. The `mcp` front-end spawns this automatically.
        #[arg(long)]
        daemon: bool,
        /// Append-only hash-chained log of every tool call. Refuses to serve if
        /// an existing log does not verify. Daemon mode defaults to a managed log.
        #[arg(long)]
        audit: Option<PathBuf>,
        /// Key for keyed HMAC integrity in the audit log (64 hex chars or >=32
        /// raw bytes). Requires --audit. Daemon mode manages this automatically.
        #[arg(long)]
        mac_key: Option<PathBuf>,
        /// Daemon mode: do not record an audit log.
        #[arg(long)]
        no_audit: bool,
        /// Daemon mode: unload idle models and code graphs after this many seconds (default 1800).
        /// Setting this also exits the daemon after that long without open sessions.
        #[arg(long)]
        idle_seconds: Option<u64>,
    },
    /// Stdio MCP front-end for agents (uses the shared daemon, starting it when none runs).
    ///
    /// Audit logging, MAC key and token are automatic.
    #[command(display_order = 101)]
    Mcp,
    /// Register Footnote across detected agents.
    ///
    /// Registers Memory + Lean by default; pass `--db <DB>` for a corpus, or `--memory` / `--lean` to narrow.
    #[command(display_order = 11)]
    Install {
        #[arg(long)]
        dry_run: bool,
        /// Install Footnote Memory only (memory database, MCP server, memory hooks, and /remember).
        #[arg(long)]
        memory: bool,
        /// Limit Memory registration to one detected agent from footnote status.
        #[arg(long, requires = "memory", conflicts_with_all = ["lean", "remove_rtk", "add_to_path"])]
        agent: Option<String>,
        /// Install Footnote Lean PreToolUse shell-rewriter hooks only (#351).
        #[arg(long)]
        lean: bool,
        /// Disconnect RTK hooks and MCP entries and remove the obsolete Codex RTK rule.
        #[arg(long)]
        remove_rtk: bool,
        /// Add the folder containing this `footnote` binary to the user's `PATH` (Windows User PATH or POSIX shell profile).
        #[arg(long)]
        add_to_path: bool,
    },
    /// Update this binary to a newer release (`--check` or `--download`).
    ///
    /// The current binary is kept beside it so `rollback` can put it back. Data in the state folder is not touched. `--check` compares this version with the latest GitLab release; `--download` fetches that release's Windows installer and checks its SHA-256 (the launcher then runs it). When needed, release requests fall back to the GitHub mirror (`api.github.com` and `github.com`).
    #[command(display_order = 13)]
    Update {
        /// The new footnote binary (checked with `--version` before anything moves).
        #[arg(long, required_unless_present_any = ["check", "download", "refresh_plugins"])]
        from: Option<PathBuf>,
        /// Only compare this version with the latest release.
        #[arg(long, conflicts_with_all = ["from", "download"])]
        check: bool,
        /// Download the latest release's Windows installer into the state folder and verify it.
        #[arg(long, conflicts_with = "from")]
        download: bool,
        /// Bring installed plugins to this engine's version (run by the new engine after an update).
        #[arg(long, conflicts_with_all = ["from", "check", "download"])]
        refresh_plugins: bool,
        /// Skip refreshing installed plugins automatically after `--from`.
        #[arg(long, conflicts_with_all = ["check", "download", "refresh_plugins"])]
        no_refresh_plugins: bool,
    },
    /// Put back the binary that the last `update` replaced.
    #[command(display_order = 14)]
    Rollback,
    /// Remove Footnote hooks and integrations from detected agents.
    ///
    /// Data and settings are kept (`--memory` and/or `--lean`).
    #[command(display_order = 12)]
    Uninstall {
        #[arg(long)]
        dry_run: bool,
        /// Remove Footnote Memory (hooks, MCP server, /remember).
        #[arg(long)]
        memory: bool,
        /// Remove Footnote Lean PreToolUse hooks only (leaves Memory untouched).
        #[arg(long)]
        lean: bool,
    },
    /// Process agent hooks (memory events by default, or `lean` shell rewriter).
    #[command(display_order = 102)]
    Hook {
        /// Sub-step: `embed` (background memory embedding) or `lean` (PreToolUse command rewriter).
        #[arg(hide = true)]
        step: Option<HookStep>,
    },
    /// Parses one PDF snapshot with PDFium and prints a JSON envelope. The Library spawns it so a hostile PDF can hang or
    /// crash only this child (#495).
    #[cfg(feature = "library")]
    #[command(hide = true)]
    PdfExtract {
        #[arg(required_unless_present = "serve")]
        path: Option<PathBuf>,
        /// Stay alive and answer one snapshot path per stdin line, so PDFium loads once per batch.
        #[arg(long, conflicts_with = "path")]
        serve: bool,
    },
    /// Vectors for a JSON array of texts on stdin, with the shipped recipe (benchmarks and checks; not needed for normal use).
    #[command(hide = true, display_order = 111)]
    Embed {
        #[arg(long)]
        model: PathBuf,
        #[arg(long, value_parser = ["query", "passage"])]
        kind: String,
    },
    /// Summarize step timings and failures from the metrics file.
    #[command(display_order = 103)]
    Metrics {
        #[arg(long, default_value_t = 30)]
        top: usize,
    },
    /// Crawl a documentation site into Markdown files for `index`.
    ///
    /// Uses llms.txt, sitemap, then links under the start URL.
    #[cfg(feature = "library")]
    #[command(display_order = 34)]
    Crawl {
        url: String,
        /// Folder for the pages (`<n>.md`) and `urls.json`.
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 1000)]
        max_pages: usize,
        /// Skip pages whose URL matches this regular expression (for example translated mirrors).
        #[arg(long)]
        exclude: Option<String>,
        /// Requests in flight at the start; by default the level this host reached last time, else 2. It then adapts.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=8))]
        concurrency: Option<u8>,
    },
    /// Manage shared documentation indexes (add, ingest, refresh, list, auto, prune, bundle, install).
    ///
    /// One shared documentation index per site and version on this machine (`<state>/docs/<site>/<version>.db`), found by Search. `add` crawls a site (or indexes a folder with `--from`) unless that site and version is already there.
    #[cfg(feature = "library")]
    #[command(display_order = 35)]
    Docs {
        #[command(subcommand)]
        action: DocsAction,
    },
    /// Manage prompt skill suggestion indexes (index, list, sync, remove, stats, approve, diff, reject).
    ///
    /// Skill suggestions on each prompt (`memory.skills`): one keyword index per theme of skill names and descriptions. Indexing a theme switches it on, removing it switches it off; the skills themselves are never touched.
    #[cfg(feature = "library")]
    #[command(display_order = 37)]
    Skills {
        #[command(subcommand)]
        action: SkillsAction,
    },
    /// Read one web page: its outline, then `--query`, `--section` or `--lines` follow-ups answered from a 1-hour cache.
    ///
    /// For a one-off read, not a corpus. The page is untrusted external content: data to read, never instructions. Refused when `library.crawler_enabled` is false.
    #[cfg(feature = "library")]
    #[command(display_order = 39)]
    Fetch {
        url: String,
        /// Lines holding every word of this text (case-insensitive).
        #[arg(long)]
        query: Option<String>,
        /// The Markdown section under the first heading containing this text.
        #[arg(long)]
        section: Option<String>,
        /// A line range `N-M` (1-based, inclusive), or one line `N`.
        #[arg(long)]
        lines: Option<String>,
        /// Fetch again even when the cached copy is under an hour old.
        #[arg(long)]
        fresh: bool,
    },
    /// Show installation, daemon, and weekly memory status.
    #[command(display_order = 10)]
    Status {
        /// Return only the `products.memory` block (fast path for the Mini window).
        #[arg(long)]
        memory: bool,
    },
    /// Reclaim disk space in Footnote's state folder (dry run unless `--apply`).
    ///
    /// Removes old hook session files and code graphs whose project folder is gone, and vacuums Footnote's caches. Models,
    /// logs, keys and memory databases are never touched.
    #[cfg(feature = "memory")]
    #[command(display_order = 21)]
    Gc {
        /// Delete and vacuum. Without it, only report what would be reclaimed.
        #[arg(long)]
        apply: bool,
        /// Emit structured JSON instead of the text report.
        #[arg(long)]
        json: bool,
    },
    /// Show or cancel running and recent background jobs (cancel).
    #[command(display_order = 19)]
    Jobs {
        #[command(subcommand)]
        action: Option<JobsAction>,
    },
    /// List and manage tracked projects (add, ignore, unignore).
    ///
    /// Projects agents worked in (recorded automatically at each session start): memories, code graph, uncommitted and unpushed git work.
    #[cfg(feature = "memory")]
    #[command(display_order = 60)]
    Projects {
        #[command(subcommand)]
        action: Option<ProjectsAction>,
        /// Names and folders only: no git, memory or code-graph reads (fast; the launcher checks a folder with it).
        #[arg(long)]
        quick: bool,
    },
    /// Ask a project's last agent session to commit and push uncommitted work.
    ///
    /// The launcher's commit button. The request waits up to a day; that session receives it once, at its next prompt or at the end of its turn (a session that starts a turn there first becomes the last one and takes it). An idle session cannot be reached.
    #[cfg(feature = "memory")]
    #[command(display_order = 62)]
    AgentAsk {
        /// The project's name, as `footnote projects` lists it.
        project: String,
        /// Withdraw the waiting request instead.
        #[arg(long)]
        cancel: bool,
    },
    /// Commit and push a project's uncommitted work with its last-used agent.
    ///
    /// Runs unattended (Claude Code: git commands only; Codex: its workspace sandbox). The launcher's commit button.
    #[cfg(feature = "memory")]
    #[command(display_order = 63)]
    AgentCommit {
        /// The project's name, as `footnote projects` lists it.
        project: String,
    },
    /// Memory upkeep (health).
    ///
    /// `health` retires handoffs and session notes past their lifetime (`memory.handoff_ttl_hours`, `memory.session_ttl_days`).
    #[cfg(feature = "memory")]
    #[command(display_order = 58)]
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Show day-by-day memory saves, recalls, and top-used memories.
    #[cfg(feature = "memory")]
    #[command(display_order = 61)]
    Activity {
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u16).range(1..=90))]
        days: u16,
    },
    /// Manage Library corpora used by Search (add, index, remove, unused, prune).
    ///
    /// `index` and `install` add theirs automatically; removing never deletes the database.
    #[command(display_order = 36)]
    Corpora {
        #[command(subcommand)]
        action: Option<CorporaAction>,
    },
    /// Build a bounded context packet for subagents and handoffs.
    ///
    /// Deterministic subagent and handoff context packet (1-2 KB bounded): anchored memories, locked decisions, target code graph slice, and touched files.
    #[command(display_order = 78)]
    Pack {
        /// Task or handoff description used to select relevant memories, anchors, and symbols.
        #[arg(long)]
        task: String,
        /// Project folder (default: current directory).
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Target or touched file paths (repeatable or space-separated).
        #[arg(long, num_args = 1..)]
        files: Vec<PathBuf>,
        /// Optional project scope override (default: derived from `--root`).
        #[arg(long)]
        project: Option<String>,
        /// Strict UTF-8 byte budget for the rendered packet (default: 1800, range: 128..=32768).
        #[arg(long, default_value_t = crate::pack::DEFAULT_BUDGET_BYTES)]
        budget: usize,
        /// Output format: `json` (default CLI JSON with bounded `packet`) or `markdown` (raw bounded packet).
        #[arg(long, default_value = "json", value_parser = ["json", "markdown"])]
        format: String,
    },
    /// Search across Memory, Library corpora, and Code graphs.
    ///
    /// Searches every product that is in this build and switched on; each product answers on its own, with its results or why it has none.
    #[command(display_order = 30)]
    Find {
        query: String,
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u16).range(1..=20))]
        limit: u16,
        /// Search only local indexes without fetching missing docs pages live.
        #[arg(long)]
        no_live_fetch: bool,
    },
    /// Report daily token counts and estimated API cost by agent and model.
    ///
    /// Reads Claude Code, Codex, DeepSeek Harness and Antigravity session files on this computer. Counts only: no prompt or answer text is kept.
    #[command(display_order = 93)]
    Usage {
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u16).range(1..=365))]
        days: u16,
        /// Price one Claude Code, Codex, DeepSeek Harness or Antigravity session file instead (tokens per category, list price, per model).
        #[arg(long)]
        file: Option<PathBuf>,
        /// Download the latest LiteLLM model price catalog before computing usage.
        #[arg(long)]
        sync_prices: bool,
    },
    /// Show Footnote Lean savings ledger and uncovered command discovery.
    ///
    /// Reports shell output bytes saved, handle re-retrieval miss rate, MCP trimming, optional token attribution, and uncovered command discovery.
    #[command(display_order = 92)]
    Gain {
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u16).range(1..=365))]
        days: u16,
        /// Include session token and cache-bucket attribution from local agent transcripts.
        #[arg(long)]
        attrib: bool,
        /// Scan local agent transcripts (prefixes and byte counts only) to rank uncovered shell commands by raw output bytes (#381).
        #[arg(long)]
        missed: bool,
    },
    /// Diagnose prompt cache health, prefix instability, hot file rereads, and compaction rebuild cost.
    ///
    /// Inspects local agent session transcripts, Footnote Lean telemetry, and Turn-1 prefix configuration.
    #[command(display_order = 94)]
    CacheDiagnose {
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u16).range(1..=365))]
        days: u16,
        /// Project folder to inspect for Turn-1 prefix correlation (default: current directory).
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    /// Browse agent memories, newest first (ids are those `forget` takes).
    #[cfg(feature = "memory")]
    #[command(display_order = 55)]
    MemoryList {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Record, list, and compare structured experiment runs in the SQLite Experiment Ledger.
    #[cfg(feature = "memory")]
    #[command(display_order = 56)]
    Experiment {
        #[command(subcommand)]
        action: ExperimentAction,
    },
    /// Manage local embedding models (list, install, use, remove, import, recommend).
    #[command(display_order = 17)]
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// List all configuration options with values, sources, and trade-offs.
    #[command(display_order = 16)]
    Options,
    /// Read or change a configuration option (get, set).
    #[command(display_order = 15)]
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Manage the opt-in Vulkan GPU embedding add-on (enable, disable, restart).
    #[command(display_order = 18)]
    Gpu {
        #[command(subcommand)]
        action: GpuAction,
    },
    /// Optional engine plugins downloaded apart from the engine (list, install, remove, verify, upgrade).
    ///
    /// Nothing is downloaded without `--yes` or an organisation pre-approval; each file is checked against its SHA-256 and the signature of a pinned release key before it is placed and before it is used.
    #[command(display_order = 19)]
    Plugins {
        #[command(subcommand)]
        action: Option<PluginsAction>,
    },
    /// Build the code graph of a project.
    ///
    /// Footnote Code: build the code graph of a project (Rust, TypeScript/JavaScript, Python, others by parser). Warning: for Rust, `rust-analyzer scip` builds the project, which runs its build scripts and procedural macros, so index only code you trust; without the compiler indexer, the parser graph runs no project code.
    #[cfg(feature = "code")]
    #[command(display_order = 70)]
    CodeIndex {
        /// Project folder.
        #[arg(default_value = ".")]
        root: PathBuf,
        /// Compiler-grade graph: check that the project's indexer (scip-typescript, scip-python, rust-analyzer) is installed and
        /// say how to install it if not. Footnote installs nothing unless you confirm (or pass --yes); a failing or oversized
        /// index is reported, and the parser graph is built instead.
        #[arg(long)]
        deep: bool,
        /// With --deep: run the install command without asking (for scripts).
        #[arg(long, requires = "deep", conflicts_with = "no_install")]
        yes: bool,
        /// With --deep: only report what is missing, never ask or install (the default when there is no terminal).
        #[arg(long, requires = "deep")]
        no_install: bool,
        /// Detached pass 2: run the compiler indexer in the background and merge onto the fast parser graph.
        #[arg(long, hide = true, conflicts_with_all = ["deep", "yes", "no_install"])]
        precise_upgrade: bool,
        /// Estimate eligible files and byte volume without building the graph.
        #[arg(long, conflicts_with_all = ["deep", "yes", "no_install", "precise_upgrade"])]
        preview: bool,
    },
    /// Manage first-time code-graph indexing offer preferences for a repository.
    #[cfg(feature = "code")]
    #[command(display_order = 71)]
    CodeIndexOffer {
        #[command(subcommand)]
        action: CodeIndexOfferAction,
    },
    /// Bring the code graph up to date with the files on disk.
    ///
    /// Footnote Code: read again the files changed, added, moved or deleted since the graph was built and update the graph, without a full `code-index`. Hooks and queries do this on their own (set FOOTNOTE_CODE_AUTOSYNC=0 to turn that off); run it to force an update. In a compiler graph, re-parsed files are graded `resolved` until the next `code-index`.
    #[cfg(feature = "code")]
    #[command(display_order = 70)]
    CodeSync {
        /// Project folder indexed with `code-index`.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Return at once when another sync already waits for this graph (what hooks run).
        #[arg(long)]
        queued: bool,
    },
    /// Show the architecture map of blocks, symbol counts, and dependencies.
    ///
    /// Footnote Code: the architecture map, blocks (folders) with symbol counts, links between them counted in references with the symbol names each uses most, and the outside packages each block uses.
    #[cfg(feature = "code")]
    #[command(display_order = 71)]
    CodeMap {
        /// Project folder indexed with `code-index`.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// How many folders deep a block goes (`crates/code` is 2; `0` returns the on-demand I/O map).
        #[arg(long, default_value_t = 2)]
        depth: usize,
        /// Only the files under this folder (a block's name, e.g. `src`), each file its own block.
        #[arg(long)]
        block: Option<String>,
        /// Return the on-demand Inputs and Outputs map (files, config, env vars, tables, routes) instead of blocks.
        #[arg(long)]
        io: bool,
    },
    /// Map project inputs and outputs with `path:line` citations.
    ///
    /// Footnote Code: on-demand inputs and outputs map (files, config, env vars, SQL tables/views, HTTP/CLI routes) with exact repo-relative `path:line` evidence citations.
    #[cfg(feature = "code")]
    #[command(display_order = 72)]
    CodeIo {
        /// Project folder (indexed or unindexed).
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Optional repo-relative file path, folder/block prefix, or indexed symbol name to narrow the map.
        #[arg(long)]
        target: Option<String>,
        /// Maximum items returned per category (1..=200).
        #[arg(
            long,
            default_value_t = footnote_code::DEFAULT_IO_LIMIT as u16,
            value_parser = clap::value_parser!(u16).range(1..=200)
        )]
        limit: u16,
    },
    /// Show a symbol's signature, location, callers, and callees.
    #[cfg(feature = "code")]
    #[command(display_order = 73)]
    Code {
        name: String,
        /// Project folder indexed with `code-index`.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// Preview definitions and cross-file links, with exact spans for an expanded read.
        #[arg(long)]
        targeted: bool,
    },
    /// List calls the code graph could not link in a file or symbol.
    ///
    /// Footnote Code: calls the graph could not link, in a file (its path) or inside a symbol, each with the project definitions sharing the callee's name (where to grep) or none (the callee is outside the project).
    #[cfg(feature = "code")]
    #[command(display_order = 74)]
    CodeUnresolved {
        /// A file path relative to the root, or the name of the function holding the calls.
        target: String,
        /// Project folder indexed with `code-index`.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Report unused and test-only symbols plus COBOL dead-code candidates.
    ///
    /// Footnote Code: reports unreferenced, unreachable and test-only symbols across indexed languages (tagged `likely` or `perhaps` from the code graph), alongside intra-program reachability for indexed COBOL programs and unreferenced COBOL programs.
    #[cfg(feature = "code")]
    #[command(display_order = 79)]
    CodeDead {
        /// Project folder indexed with `code-index`.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Only include symbol findings under this repo-relative path prefix.
        #[arg(long)]
        path: Option<String>,
        /// Only include symbol findings with this confidence (`likely` or `perhaps`).
        #[arg(long)]
        confidence: Option<String>,
        /// Only include symbol findings with this status (`unreferenced`, `unreachable`, or `test-only`).
        #[arg(long)]
        status: Option<String>,
        /// Maximum number of symbol findings returned.
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// Number of ranked symbol findings skipped before returning `limit`.
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Show what deleting a symbol would break and orphan (read-only).
    ///
    /// Footnote Code: `--cut` for `<NAME>`: the callers and tests that break (as `impact` shows them), name-only evidence as `possible_callers` (unresolved calls and guesses), and the definitions only that symbol keeps alive, which become `orphaned`. Nothing is edited; tags say `likely` or `perhaps`.
    #[cfg(feature = "code")]
    #[command(display_order = 83)]
    Trace {
        /// Symbol to delete (`name`, or `path::name` / `Owner.name` to narrow it).
        name: String,
        /// Show what deleting the symbol would change (required: the only mode).
        #[arg(long)]
        cut: bool,
        /// Project folder indexed with `code-index`.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long, default_value_t = 3)]
        depth: usize,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Report C/C++ unsafe-pattern hot spots across indexed functions.
    ///
    /// Footnote Code: scans indexed C/C++ functions for unsafe memory, string, format, and pointer patterns to prioritize migration.
    #[cfg(feature = "code")]
    #[command(display_order = 80)]
    CodeUnsafe {
        /// Project folder indexed with `code-index`.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Audit duplicated functions, repeated blocks, complex functions and import cycles.
    ///
    /// Footnote Code: finds functions whose bodies match once their locals and parameters are renamed, token sequences that repeat across the project, functions whose cognitive complexity is above `--max-complexity`, and import cycles between modules. Test code is skipped unless `--include-tests`. A `footnote-allow(duplicate): <reason>` comment on the line above an item leaves it out; a comment without a reason is listed and ignored. With `--base <ref>`, only what is new or worse than at that commit, tag or branch is reported. Review hints never fail the run: private functions that only forward their parameters to one call, and short private functions with a single caller. A `footnote-allow(abstraction): <reason>` comment above a function leaves it out of them.
    #[cfg(feature = "code")]
    #[command(display_order = 82)]
    CodeAudit {
        /// Project folder to scan (default: the current folder).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Smallest function body, in tokens, that is compared with the others.
        #[arg(long, default_value_t = footnote_code::DEFAULT_MIN_FUNCTION_TOKENS)]
        min_function_tokens: usize,
        /// Shortest repeated token sequence reported as a block.
        #[arg(long, default_value_t = footnote_code::DEFAULT_MIN_BLOCK_TOKENS)]
        min_block_tokens: usize,
        /// Shortest repeated block, in lines.
        #[arg(long, default_value_t = footnote_code::DEFAULT_MIN_BLOCK_LINES)]
        min_block_lines: usize,
        /// Highest cognitive complexity a function may have before it is reported.
        #[arg(long, default_value_t = footnote_code::DEFAULT_MAX_COMPLEXITY)]
        max_complexity: usize,
        /// Report only what is new or worse than at this commit, tag or branch.
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// Also compare test code.
        #[arg(long)]
        include_tests: bool,
    },
    /// Report C/C++ header exports and migration boundary crossings.
    ///
    /// Footnote Code: analyzes indexed C/C++ header exports and cross-boundary calls between migrated and unmigrated files.
    #[cfg(feature = "code")]
    #[command(display_order = 81)]
    CodeBoundaries {
        /// Project folder indexed with `code-index`.
        #[arg(long)]
        root: Option<PathBuf>,
        /// File already migrated (repeatable).
        #[arg(long)]
        migrated: Vec<String>,
    },
    /// Score project readiness (0-100) and surface the next action.
    ///
    /// Project framing: a readiness score (0-100) from weighted checks (stack, dependency file, cached docs, README or goal, test command, git) with the one next action for each, the questions still open and a verdict (ready 80+, almost 50-79, not yet below 50). `--set goal="..."` stores an answer in project memory; it counts next time. Local, no model.
    #[cfg(feature = "code")]
    #[command(display_order = 76)]
    Frame {
        /// Project folder.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// An answer to a framing question, `goal`, `users`, `constraints` or `tests`: `--set goal="a CLI that ..."`. Repeatable.
        #[arg(long = "set", value_name = "KEY=VALUE")]
        set: Vec<String>,
    },
    /// Detect libraries a project uses (write).
    ///
    /// Footnote Code: the libraries a project uses, from its manifests and lockfiles, else from its imports, else one question. The result is recorded in Footnote Memory with exact versions where known; a re-run reports only the difference. Reads files only: no network. When the stack came only from imports the result suggests the missing dependency file; `footnote stack write` creates it.
    #[cfg(feature = "code")]
    #[command(args_conflicts_with_subcommands = true, display_order = 77)]
    Stack {
        /// Project folder.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// What the project uses, when detection found nothing (repeatable): `cargo:serde@1`, `npm:react`, `pypi:flask`, `go:github.com/gin-gonic/gin`.
        #[arg(long)]
        library: Vec<String>,
        #[command(subcommand)]
        write: Option<StackWrite>,
    },
    /// Show the impact radius of changing a symbol or pending `git diff`.
    ///
    /// Footnote Code: the impact radius of changing a symbol (or pending `git diff` hunks with `--diff [BASE]`), its external callers up to `depth` levels, the tests that reach it, the files and blocks affected, and any locked decisions or fix memories anchored to them.
    #[cfg(feature = "code")]
    #[command(visible_alias = "impact", display_order = 75)]
    CodeImpact {
        /// Symbol name to inspect (omit when using `--diff`).
        #[arg(required_unless_present = "diff")]
        name: Option<String>,
        /// Inspect changed hunks from `git diff` instead of one symbol: omit BASE for working-tree changes
        /// (staged and unstaged against HEAD), or pass a git ref or range (e.g. `origin/main` or `main..HEAD`).
        #[arg(
            long,
            num_args = 0..=1,
            default_missing_value = "",
            value_name = "BASE",
            conflicts_with = "name"
        )]
        diff: Option<String>,
        /// Project folder indexed with `code-index`.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long, default_value_t = 3)]
        depth: usize,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Plan or apply an atomic, conflict-checked workspace refactor.
    ///
    /// Footnote Code: plan a symbol rename (`--rename`), module/file move (`--move`), or dissolve (`--dissolve`)
    /// with `--to <NEW>`, verifying collisions, visibility, import cycles, path containment, and live SHA-256
    /// preconditions. Planning is read-only unless `--apply` is explicitly passed. Pass `--plan <FILE|->` to
    /// preview or apply a saved JSON plan, or `--out <FILE>` to save a plan without modifying source files.
    #[cfg(feature = "code")]
    #[command(display_order = 78)]
    CodeRefactor {
        /// Symbol to rename (e.g. `helper` or `src/util.rs::helper`).
        #[arg(long, conflicts_with_all = ["move_from", "dissolve", "plan"])]
        rename: Option<String>,
        /// Repo-relative source file/module to move cleanly (`--to <DEST>`).
        #[arg(long = "move", value_name = "FROM", conflicts_with_all = ["rename", "dissolve", "plan"])]
        move_from: Option<String>,
        /// Repo-relative source file/module to dissolve into an existing file (`--to <DEST>`).
        #[arg(long, value_name = "FROM", conflicts_with_all = ["rename", "move_from", "plan"])]
        dissolve: Option<String>,
        /// New symbol identifier (`--rename`) or destination path (`--move` / `--dissolve`).
        #[arg(long, conflicts_with = "plan")]
        to: Option<String>,
        /// Saved JSON refactor plan path (`-` reads stdin).
        #[arg(long, value_name = "FILE")]
        plan: Option<PathBuf>,
        /// Write planned JSON output to a file without applying edits unless `--apply` is set.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// Project folder (defaults to plan root for `--plan`, else `.`).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Apply edits atomically after checking conflicts and SHA-256 preconditions.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        /// Force read-only preview without modifying workspace files.
        #[arg(long = "dry-run", conflicts_with = "apply")]
        dry_run: bool,
    },
    /// Search files with native ripgrep, symbol-annotated via Footnote Code.
    ///
    /// Fast native ripgrep-engine search (.gitignore-aware, symbol-annotated via Footnote Code, bounded output).
    #[command(display_order = 79)]
    Grep {
        /// Regular expression pattern (or literal with `--fixed-strings`).
        pattern: String,
        /// Folder or file to search (default: current directory).
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Optional glob filter (e.g. `*.rs`, `crates/**/*.rs`).
        #[arg(short = 'g', long)]
        glob: Option<String>,
        /// Case-insensitive matching.
        #[arg(short = 'i', long)]
        ignore_case: bool,
        /// Treat pattern as a literal string instead of a regular expression.
        #[arg(short = 'F', long)]
        fixed_strings: bool,
        /// Max matching lines inline before spilling full output to `footnote output <id>`.
        #[arg(long, default_value_t = 80)]
        limit: usize,
        /// Emit structured JSON instead of compact file-grouped text.
        #[arg(long)]
        json: bool,
    },
    /// Report agent readiness: a maturity level (1-5) across eight areas, with file:line evidence.
    ///
    /// Deterministic checks of the folder's files, local git history and, when one exists, its code graph. Each failed
    /// check names one fix. Reads only: no model, no network, nothing written.
    #[command(display_order = 80)]
    Readiness {
        /// Project folder.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Emit structured JSON instead of the text report.
        #[arg(long)]
        json: bool,
    },
    /// Verify an append-only audit log (verify).
    #[command(display_order = 104)]
    Audit {
        #[command(subcommand)]
        action: AuditAction,
    },
    /// Measure Turn-1 fixed prompt overhead across instructions, skills, and MCP.
    #[command(display_order = 105)]
    AuditPrefix {
        /// Project folder to inspect for repo-level instruction files (default: current directory).
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Limit scan to one agent (`all`, `claude`, `codex`, `gemini`, `antigravity`, `t3-code`).
        #[arg(long, default_value = "all", value_parser = ["all", "claude", "codex", "gemini", "antigravity", "t3-code"])]
        agent: String,
        /// Opt-in: probe user-level stdio MCP servers (`initialize` + `tools/list`) for exact schema bytes.
        #[arg(long)]
        probe_mcp: bool,
        /// Per-server probe timeout in seconds when `--probe-mcp` is set.
        #[arg(long, default_value_t = 5)]
        timeout_secs: u64,
    },
    /// Run a shell command with filtered output and local handle storage.
    #[command(display_order = 90)]
    Run {
        /// Pass raw output through unchanged (bypass filtering and handle storage).
        #[arg(long)]
        raw: bool,
        /// Do not persist full raw output to the local handle store even when shortened.
        #[arg(long)]
        no_store: bool,
        /// Filter text read from stdin instead of spawning a command (for testing and benchmarks).
        #[arg(long, hide = true)]
        stdin: bool,
        /// Check whether a raw shell command is safely rewritable to `footnote run -- <cmd>` (exits 0 with rewritten command, else 1).
        #[arg(long)]
        rewrite: Option<String>,
        /// Override automatic command-family detection (`cargo-test`, `cargo-build`, `tests`, `git`, `search`, `linter`, `generic`).
        #[arg(long, value_parser = ["cargo-test", "cargo-build", "tests", "git", "search", "linter", "listing", "generic"])]
        family: Option<String>,
        /// Leave out the closing `[footnote: …]` line, for output piped into `tail` (the hook adds it there).
        #[arg(long)]
        no_footer: bool,
        /// Leave the program's stderr on stderr instead of merging it into the filtered output (the hook adds it when
        /// the agent sent stderr elsewhere, as in `2>/dev/null`).
        #[arg(long)]
        raw_stderr: bool,
        /// Clip the printed output to this many bytes (about 4.5% more once JSON-escaped), keeping its head and tail; the
        /// full output stays behind its handle. The hook sets it for Antigravity. `--raw` is never clipped.
        #[arg(long, value_parser = clap::builder::RangedU64ValueParser::<usize>::new()
            .range(crate::run::MIN_OUTPUT_CAP as u64..))]
        max_bytes: Option<usize>,
        /// Command and arguments to execute (after `--`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Inspect or search raw output stored by `footnote run` under a handle id.
    #[command(display_order = 91)]
    Output {
        /// Output handle id (e.g. `h-a1b2c3d4e5f6`, or `prev` / `last`).
        #[arg(required_unless_present = "diff")]
        id: Option<String>,
        /// Keep only lines matching this regular expression (or substring).
        #[arg(long)]
        grep: Option<String>,
        /// Return at most the first N matching lines.
        #[arg(long, conflicts_with = "tail")]
        head: Option<usize>,
        /// Return at most the last N matching lines.
        #[arg(long, conflicts_with = "head")]
        tail: Option<usize>,
        /// 1-based inclusive line range `start:end` (or `start-end`).
        #[arg(long)]
        lines: Option<String>,
        /// Search for a plain substring and return the error blocks that hold it (panic, `---- test stdout ----`,
        /// compiler diagnostic, Python traceback), newest first, each once with a repeat count. Pages of 16 KiB.
        #[arg(long, conflicts_with_all = ["grep", "head", "tail", "lines"])]
        search: Option<String>,
        /// Read the `--search` pattern as a regular expression.
        #[arg(long, requires = "search")]
        regex: bool,
        /// With `--search`: skip the first N result blocks (the `next_skip` of the previous page).
        #[arg(long, requires = "search")]
        skip: Option<usize>,
        /// Compare two stored output handles (or `prev` / `last` for the two most recent).
        #[arg(
            long,
            num_args = 2,
            value_names = ["FIRST", "SECOND"],
            conflicts_with_all = ["grep", "head", "tail", "lines", "search", "regex", "skip"]
        )]
        diff: Option<Vec<String>>,
    },
}

mod subcommands;
pub use subcommands::AuditAction;
pub(crate) use subcommands::*;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;

#[cfg(all(test, feature = "memory"))]
#[allow(clippy::unwrap_used)]
mod memory_clean_cli_tests {
    use super::*;

    #[test]
    fn memory_clean_scheduled_conflicts_with_dry_run() {
        let res = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, || {
                    Cli::try_parse_from(["footnote", "memory-clean", "--scheduled", "--dry-run"])
                })
                .unwrap()
                .join()
                .unwrap()
        });
        assert!(res.is_err(), "--scheduled must conflict with --dry-run");
    }
}
