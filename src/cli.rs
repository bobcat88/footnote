//! The clap definitions of every `footnote` command. `app::run` parses them and dispatches each one.
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[cfg(feature = "library")]
const DEFAULT_MAX_FILES: usize = 250_000;
#[cfg(feature = "library")]
const DEFAULT_MAX_MIB: u64 = 4096;
#[cfg(all(feature = "encryption", windows))]
const AFTER_HELP: &str = "Product groups:\n  Setup & Status:       status, install, uninstall, update, rollback, config, options, models, gpu, plugins, jobs, personal\n  Library:              find, search, get, index, crawl, docs, corpora, skills, rebuild-embeddings\n  Memory:               memory-recall, memory-pack, remember, forget, memory-restore, memory-list, memory-review, memory-clean, memory (health), memory-tag, memory-rescope, experiment, projects, activity, agent-ask, agent-commit\n  Code:                 code-index, code-index-offer, code-sync, code-map, code-io, code-dead, code-unsafe, code-boundaries, code, code-unresolved, code-impact (impact), code-refactor, frame, stack, pack, grep, readiness\n  Lean & Usage:         run, output, gain, usage, cache-diagnose\n  Advanced / Internal:  serve, mcp, hook, metrics, audit, audit-prefix, propose, validate, get-record, backup, stats";

#[cfg(not(all(feature = "encryption", windows)))]
const AFTER_HELP: &str = "Product groups:\n  Setup & Status:       status, install, uninstall, update, rollback, config, options, models, gpu, plugins, jobs\n  Library:              find, search, get, index, crawl, docs, corpora, skills, rebuild-embeddings\n  Memory:               memory-recall, memory-pack, remember, forget, memory-restore, memory-list, memory-review, memory-clean, memory (health), memory-tag, memory-rescope, experiment, projects, activity, agent-ask, agent-commit\n  Code:                 code-index, code-index-offer, code-sync, code-map, code-io, code-dead, code-unsafe, code-boundaries, code, code-unresolved, code-impact (impact), code-refactor, frame, stack, pack, grep, readiness\n  Lean & Usage:         run, output, gain, usage, cache-diagnose\n  Advanced / Internal:  serve, mcp, hook, metrics, audit, audit-prefix, propose, validate, get-record, backup, stats";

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
pub(crate) enum Action {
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
        query: String,
        /// Default: hybrid when the corpus has vectors from models installed in Footnote's models folder, otherwise lexical
        #[arg(long, value_parser = ["lexical", "hybrid"])]
        mode: Option<String>,
        /// Local embedding model directory, hybrid mode only; repeat for an ensemble (default: the corpus's installed models)
        #[arg(long)]
        model: Vec<PathBuf>,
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
    /// Store agent memories read as a JSON array on stdin (agent memory database only).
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
        /// claude or codex; kept for the scheduled runs.
        #[arg(long)]
        agent: Option<String>,
        /// The model to ask (default: haiku for claude, Codex's own default); kept for the scheduled runs.
        #[arg(long)]
        model: Option<String>,
        /// Started by the hook on schedule: records the outcome and the next run.
        #[arg(long, hide = true)]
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
    /// Build a session-start pack of handoffs, project context, and preferences.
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
    /// The current binary is kept beside it so `rollback` can put it back. Data in the state folder is not touched. `--check` compares this version with the latest GitLab release; `--download` fetches that release's Windows installer and checks its SHA-256 (the launcher then runs it).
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
    PdfExtract { path: PathBuf },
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
    /// Show installation, daemon, and weekly memory status.
    #[command(display_order = 10)]
    Status {
        /// Return only the `products.memory` block (fast path for the Mini window).
        #[arg(long)]
        memory: bool,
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
    },
    /// Report daily token counts and estimated API cost by agent and model.
    ///
    /// Reads Claude Code and Codex session files on this computer. Counts only: no prompt or answer text is kept.
    #[command(display_order = 93)]
    Usage {
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u16).range(1..=365))]
        days: u16,
        /// Price one Claude Code or Codex session file instead (tokens per category, list price, per model).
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
    /// Report COBOL dead-code candidates and unreferenced programs.
    ///
    /// Footnote Code: intra-program reachability analysis for indexed COBOL programs, reporting unreachable paragraphs/sections and programs with zero callers in the indexed workspace.
    #[cfg(feature = "code")]
    #[command(display_order = 79)]
    CodeDead {
        /// Project folder indexed with `code-index`.
        #[arg(long, default_value = ".")]
        root: PathBuf,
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
#[derive(Clone, clap::ValueEnum)]
pub(crate) enum HookStep {
    #[cfg(feature = "memory")]
    Embed,
    Lean,
}
#[derive(Subcommand)]
pub(crate) enum ModelsAction {
    /// Known models, which are installed, which Footnote Memory uses.
    List,
    /// Download models (the only command that uses the network): pinned revisions, checked hashes. A GGUF model first needs the
    /// optional GGUF runtime: without `--yes`, its version and size are shown and nothing is downloaded.
    Install {
        names: Vec<String>,
        /// Consent to download the GGUF runtime too, when a GGUF model needs it and it is not installed.
        #[arg(long)]
        yes: bool,
    },
    /// Make Footnote Memory use these installed models (one to three).
    Use { names: Vec<String> },
    /// Delete an installed model that nothing uses.
    Remove { name: String },
    /// Copy a GGUF embedding model into the models folder so `models use` can pick it (needs the optional GGUF runtime).
    Import { file: PathBuf },
    /// Recommend models from this machine (CPU, RAM, GPU), licence constraint, and language (or `--db`).
    Recommend {
        /// Restrict recommendations to permissive commercial-safe models (MIT / Apache-2.0).
        #[arg(long)]
        commercial: bool,
        /// Target corpus language (`en`, `fr`, or `mixed`); overrides `--db` language sampling.
        #[arg(long, value_parser = ["en", "fr", "mixed"])]
        language: Option<String>,
    },
}
#[cfg(feature = "memory")]
#[derive(Subcommand)]
pub(crate) enum MemoryAction {
    /// Retire handoffs and session notes past their lifetime; they stay as history (`memory-restore` brings one back).
    ///
    /// A handoff expires `memory.handoff_ttl_hours` (default 48) after it was saved; a session note after
    /// `memory.session_ttl_days` (default 14). Only `session` memories are touched, and never global or personal ones.
    /// The daemon runs this at start and once a day; this runs it now and prints what was retired.
    Health {
        /// Handoff lifetime in hours for this run, instead of `memory.handoff_ttl_hours`.
        #[arg(long, value_name = "HOURS", value_parser = clap::value_parser!(u64).range(1..=8760))]
        handoff_ttl: Option<u64>,
        /// List what would be retired; change nothing and record no run.
        #[arg(long)]
        dry_run: bool,
        /// Print the last recorded run (time and counts) and the lifetimes in force; run nothing.
        #[arg(long, conflicts_with_all = ["handoff_ttl", "dry_run"])]
        last: bool,
    },
    /// List fix memories by distinct-session recurrence count for guardrail triage.
    Recurrences {
        /// Filter to a project scope (plus global memories).
        #[arg(long)]
        project: Option<String>,
        /// Maximum number of fix memories to return.
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: u16,
    },
}

#[cfg(feature = "library")]
#[derive(Subcommand)]
pub(crate) enum DocsAction {
    /// Index a site's docs once per machine: reuse the cached database for that site and version, else crawl and index.
    Add {
        /// Documentation start page (omit with `--from`).
        url: Option<String>,
        /// Index this folder of Markdown files instead of crawling.
        #[arg(long)]
        from: Option<PathBuf>,
        /// Cache name; defaults to the start URL's host.
        #[arg(long)]
        site: Option<String>,
        /// Library version; defaults to `latest`. A new version is a new database; old ones are kept until `prune`.
        #[arg(long)]
        version: Option<String>,
        #[arg(long, default_value_t = 1000)]
        max_pages: usize,
        /// Embedding model folder for the background step; repeat for an ensemble (default: the models Footnote Memory uses).
        #[arg(long)]
        model: Vec<PathBuf>,
        /// Keyword index only: skip the background embedding.
        #[arg(long)]
        no_embed: bool,
        /// Re-crawl and replace an existing cached `(site, version)` corpus.
        #[arg(long)]
        force: bool,
    },
    /// Several libraries: each is searchable by keywords once indexed; embeddings follow in the background, largest last.
    Ingest {
        #[arg(required = true)]
        urls: Vec<String>,
        /// Project folder: libraries it imports most often are indexed and embedded first.
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long, default_value_t = 1000)]
        max_pages: usize,
        #[arg(long)]
        model: Vec<PathBuf>,
        #[arg(long)]
        no_embed: bool,
    },
    /// The background embedding worker that `add` and `ingest` start (one job per database).
    #[command(hide = true)]
    Embed {
        #[arg(long, required_unless_present = "skip")]
        model: Vec<PathBuf>,
        /// Drop matching queued/running libraries from the embedding queue while keeping keyword search working.
        #[arg(long)]
        skip: Vec<String>,
        dbs: Vec<PathBuf>,
    },
    /// Re-check cached documentation without crawling it again: a conditional request per page, then only changed pages are
    /// re-indexed (keyword index first, embeddings in the background), removed pages dropped, new pages added.
    Refresh {
        /// One library (site); default every cached entry.
        library: Option<String>,
        #[arg(long)]
        model: Vec<PathBuf>,
        /// Keyword index only: skip the background embedding.
        #[arg(long)]
        no_embed: bool,
        /// Update the page cap for this corpus so more pages can be discovered.
        #[arg(long)]
        max_pages: Option<usize>,
    },
    /// Cached documentation: site, version, keyword-only / embedding n/m / ready, pages, size and date.
    List,
    /// Offer or run automatic docs fetching for a project's detected stack (#633).
    #[cfg(feature = "code")]
    Auto {
        /// Project folder or recorded project name (omit to list all projects' auto-docs state).
        project: Option<String>,
        /// Approve fetching library docs for this project and queue uncached libraries now.
        #[arg(long, conflicts_with = "no")]
        yes: bool,
        /// Decline automatic library docs fetching for this project.
        #[arg(long, conflicts_with = "yes")]
        no: bool,
        /// Keyword index only: skip background embedding when fetching.
        #[arg(long)]
        no_embed: bool,
        #[arg(long, default_value_t = 1000)]
        max_pages: usize,
        #[arg(long)]
        model: Vec<PathBuf>,
    },
    /// Pause background document embedding after the batch in flight (#632).
    Pause,
    /// Resume background document embedding from its committed batches (#632).
    Resume {
        #[arg(long)]
        model: Vec<PathBuf>,
    },
    /// Delete every version older than the newest of its site.
    Prune,
    /// Remove a cached doc site (all versions, or one `--version`) and unregister it from corpora.
    Remove {
        site: String,
        #[arg(long)]
        version: Option<String>,
    },
    /// Build the keyword search index of a cached doc site (all versions, or one `--version`) now, so its searches stop
    /// using the slower full-text scan. Refused while the site is crawled.
    Reindex {
        site: String,
        #[arg(long)]
        version: Option<String>,
    },
    /// Record the source licence of a cached library; `bundle` needs it.
    Licence {
        library: String,
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        name: String,
        /// Whether the licence allows redistributing the indexed text (`true` or `false`).
        #[arg(long, action = clap::ArgAction::Set)]
        redistributable: bool,
        /// The docs site the pages came from.
        #[arg(long)]
        url: String,
    },
    /// Make a signing key for bundles (private key file, never overwritten); prints the public key.
    Keygen { file: PathBuf },
    /// Build a signed bundle of a cached library (refused without a recorded, redistributable licence).
    Bundle {
        library: String,
        #[arg(long)]
        version: Option<String>,
        /// Private key file from `docs keygen`.
        #[arg(long)]
        key: PathBuf,
        /// Output file; default `<library>-<version>.fnbundle`.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Install a bundle (file or https URL) after checking its signature and hash.
    Install {
        source: String,
        /// Also trust this public key (hex), besides the key built into Footnote.
        #[arg(long)]
        trust_key: Vec<String>,
    },
}

#[cfg(feature = "memory")]
#[derive(Subcommand)]
pub(crate) enum ProjectsAction {
    /// List a folder as a project now, under the name an agent session there would record.
    Add { folder: String },
    /// Stop listing a project and recording it when an agent starts a session there; its memories stay.
    Ignore { project: String },
    /// List and record an ignored project again, from its next agent session.
    Unignore { project: String },
}

#[cfg(feature = "library")]
#[derive(Subcommand)]
pub(crate) enum SkillsAction {
    /// Index every SKILL.md under the folders as one theme (at most 100 skills), replacing that theme's index.
    Index {
        theme: String,
        #[arg(required = true)]
        folders: Vec<PathBuf>,
    },
    /// The themes switched on.
    List,
    /// Discover local agent skill folders and refresh their theme indexes.
    Sync,
    /// Switch a theme off: delete its index.
    Remove { theme: String },
    /// Per skill: times suggested, read by the agent, and its scripts' runs and failures (#443).
    Stats,
    /// Change a skill in the agent layer (#444), from a JSON object on stdin mapping a path inside the skill folder to its
    /// new text (null deletes the file). The first change copies the curated skill of that name. Live at once.
    Revise {
        name: String,
        /// Only for this project (as Footnote names it); without it, for every project.
        #[arg(long)]
        project: Option<String>,
        /// Why the skill changes; kept with the revision.
        #[arg(long)]
        reason: String,
    },
    /// Every revision of an agent skill, with the live one.
    Revisions {
        name: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// Make an earlier revision of an agent skill live again, as a new revision.
    Restore {
        name: String,
        revision: u64,
        #[arg(long)]
        project: Option<String>,
    },
    /// Stop serving the agent version of a skill: the curated skill is suggested again. Revisions are kept.
    Drop {
        name: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// Serve the agent's pending change to a skill's scripts (#445); `footnote memory-review` lists them.
    Approve {
        name: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// What the agent's pending change to a skill changes, line by line, against the version it would replace.
    Diff {
        name: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// Refuse the agent's pending change to a skill; it stays in the history as rejected.
    Reject {
        name: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// Suggest a muted skill again (#448): one never read in 10 suggestions an agent could be seen to skip.
    Unmute { name: String },
}

#[cfg(feature = "memory")]
#[derive(Subcommand)]
pub(crate) enum ExperimentAction {
    /// Record one experiment run with parameters, metrics, status, and rationale.
    Record {
        #[arg(long)]
        project: String,
        #[arg(long)]
        slot: String,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        commit: Option<String>,
        #[arg(long)]
        params: Option<String>,
        #[arg(long)]
        metrics: Option<String>,
        #[arg(long)]
        metric: Option<String>,
        #[arg(long)]
        value: Option<f64>,
        #[arg(long)]
        status: String,
        #[arg(long)]
        why: String,
    },
    /// List recent experiment runs, optionally filtered by project and slot.
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        slot: Option<String>,
        #[arg(long, default_value_t = 20)]
        last: usize,
    },
    /// Compare recent experiment runs against a baseline (`best` or an experiment id).
    Compare {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        slot: Option<String>,
        #[arg(long, default_value = "best")]
        baseline: String,
        #[arg(long, default_value_t = 5)]
        last: usize,
    },
}

#[derive(Subcommand)]
pub(crate) enum JobsAction {
    /// Cancel a running or queued embedding job (keeps keyword search working).
    Cancel { id: String },
}

#[derive(Subcommand)]
pub(crate) enum CorporaAction {
    /// Add a corpus database to the list.
    Add { db: PathBuf },
    /// Index a local folder of documents into a Footnote corpus offline and register it (#135).
    #[cfg(feature = "library")]
    Index {
        folder: PathBuf,
        /// Keyword index only: skip background embedding.
        #[arg(long)]
        no_embed: bool,
    },
    /// Drop a corpus database from the list (the database itself stays).
    Remove { db: PathBuf },
    /// Build a registered corpus's keyword search index now. Refused while its folder is being indexed.
    Reindex { db: PathBuf },
    /// List registered corpora that have never been searched.
    Unused,
    /// Remove never-searched or missing corpora from the Search list (database files stay on disk).
    Prune {
        #[arg(long)]
        dry_run: bool,
        /// Remove only entries whose database file is missing on disk. An entry that cannot be checked (no permission, its
        /// drive or share not answering) is kept and counted as `unchecked`.
        #[arg(long)]
        missing: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ConfigAction {
    /// One option's value, or every option without a key.
    Get { key: Option<String> },
    /// Set an option, for example `footnote config set memory.enabled false`.
    Set { key: String, value: String },
}
#[derive(Subcommand)]
pub(crate) enum PluginsAction {
    /// Every plugin of this engine: installed or available, size, version, source, policy and last check.
    List,
    /// Install a plugin. Without `--yes`, shows what would be downloaded (name, reason, size, source) and fetches nothing.
    Install {
        /// Plugin id, as `plugins list` shows it (for example `gpu-vulkan`).
        name: String,
        /// Consent to the download.
        #[arg(long)]
        yes: bool,
        /// Install from this local file instead of downloading (offline machines); no network request is made.
        #[arg(long)]
        from: Option<PathBuf>,
        /// The file's signature, when it is not beside the file as `<file>.sig`.
        #[arg(long, requires = "from")]
        sig: Option<PathBuf>,
    },
    /// Remove an installed plugin and its install record.
    Remove { name: String },
    /// Check installed plugins against this engine (ABI, version) and their recorded SHA-256.
    Verify { name: Option<String> },
    /// Bring installed plugins to this engine's version; plugins that are not installed are left alone.
    Upgrade {
        /// Consent to the downloads.
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Subcommand)]
pub(crate) enum GpuAction {
    /// Download and verify the Vulkan GPU add-on from the matching GitLab release, then turn GPU embedding on.
    Enable,
    /// Turn GPU embedding off and remove the downloaded Vulkan GPU add-on.
    Disable,
    /// Stop running Footnote daemons and workers cleanly, finish any pending removal, and resume docs embedding.
    Restart,
}
#[derive(Subcommand)]
pub enum AuditAction {
    /// Recompute the hash chain and report the first break, if any.
    Verify {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        mac_key: Option<PathBuf>,
        /// Pinned head hash. Detects tail truncation, which a bare hash chain
        /// cannot: without an out-of-band head, dropping the last line verifies.
        #[arg(long)]
        expect_last: Option<String>,
        /// Accept entries signed with the pre-v2 MAC, which leaves their tool, args and outcome unauthenticated.
        /// The report then says "partial_legacy" instead of "verified".
        #[arg(long)]
        allow_legacy: bool,
    },
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::collections::{BTreeMap, BTreeSet};

    /// Parsing or rendering the full `Cli` needs an 8 MB stack (#265); a test thread has 2 MB.
    fn with_large_stack<F, R>(f: F) -> R
    where
        F: FnOnce() -> R + Send,
        R: Send,
    {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, f)
                .unwrap()
                .join()
                .unwrap()
        })
    }

    fn parse(args: &[&str]) -> std::result::Result<Cli, clap::Error> {
        let owned: Vec<String> = std::iter::once("footnote")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect();
        with_large_stack(move || Cli::try_parse_from(owned))
    }

    fn parse_commands(help: &str) -> Vec<(String, String)> {
        let mut in_commands = false;
        let mut entries: Vec<(String, String)> = Vec::new();
        for line in help.lines() {
            if !in_commands {
                if line.trim() == "Commands:" {
                    in_commands = true;
                }
                continue;
            }
            if line.trim().is_empty() {
                continue;
            }
            if !line.starts_with(' ') {
                break;
            }
            if line.starts_with("  ") && !line.starts_with("   ") {
                let trimmed = line.trim_start();
                let mut split = trimmed.splitn(2, char::is_whitespace);
                let name = split.next().unwrap_or("").to_string();
                let desc = split.next().unwrap_or("").trim().to_string();
                if !name.is_empty() {
                    entries.push((name, desc));
                }
            } else if let Some(last) = entries.last_mut() {
                let cont = line.trim();
                if !cont.is_empty() {
                    if !last.1.is_empty() {
                        last.1.push(' ');
                    }
                    last.1.push_str(cont);
                }
            }
        }
        assert!(in_commands, "missing Commands: section in help:\n{help}");
        assert!(!entries.is_empty(), "empty Commands: section:\n{help}");
        entries
    }

    #[test]
    fn help_metadata_descriptions_groups_and_parent_subcommands() {
        with_large_stack(|| {
            let mut root = Cli::command();
            let help = root.render_help().to_string();

            let commands_start = help
                .find("Commands:\n")
                .or_else(|| help.find("Commands:\r\n"))
                .expect("missing Commands: section in --help");
            let options_start = help[commands_start..]
                .find("\nOptions:")
                .map(|i| commands_start + i)
                .expect("missing Options: section in --help");
            let commands_block = &help[commands_start..options_start];

            let parsed = parse_commands(&help);
            for (name, desc) in &parsed {
                assert!(
                    !desc.is_empty(),
                    "command {name:?} has no description in --help"
                );
            }
            assert!(
                !help.contains("Register this corpus as an MCP server in every detected agent."),
                "stale duplicate install description should not appear in --help"
            );
            assert!(
                !commands_block.contains("(#"),
                "Commands: block should not contain internal (#...) issue tags:\n{commands_block}"
            );
            for group in [
                "Setup & Status:",
                "Library:",
                "Memory:",
                "Code:",
                "Lean & Usage:",
                "Advanced / Internal:",
            ] {
                assert!(
                    help.contains(group),
                    "missing product group header {group:?} in after_help"
                );
            }

            let top_commands: BTreeMap<String, String> = parsed.iter().cloned().collect();
            let mut key_cmds = vec![
                "corpora", "models", "config", "gpu", "plugins", "install", "jobs", "audit",
            ];
            let mut parents = vec![
                "config", "models", "gpu", "plugins", "jobs", "audit", "corpora",
            ];
            if cfg!(feature = "library") {
                key_cmds.extend(["docs", "skills"]);
                parents.extend(["docs", "skills"]);
            }
            if cfg!(feature = "memory") {
                key_cmds.extend(["projects", "memory-clean"]);
                parents.push("projects");
            }
            if cfg!(feature = "code") {
                key_cmds.extend(["code-index", "stack"]);
                parents.push("stack");
            }

            for cmd_name in key_cmds {
                let mut sub = root
                    .find_subcommand(cmd_name)
                    .unwrap_or_else(|| panic!("missing subcommand {cmd_name:?}"))
                    .clone();
                let out = sub.render_help().to_string();
                assert!(
                    !out.trim().is_empty(),
                    "{cmd_name} --help produced empty output"
                );
            }

            for parent in parents {
                let desc = top_commands
                    .get(parent)
                    .unwrap_or_else(|| panic!("missing parent command {parent:?} in --help"));
                let open = desc.rfind('(').unwrap_or_else(|| {
                    panic!("{parent} description missing subcommand list: {desc:?}")
                });
                let close = desc[open + 1..]
                    .find(')')
                    .map(|i| open + 1 + i)
                    .unwrap_or_else(|| panic!("{parent} description has unclosed '(': {desc:?}"));
                let listed: Vec<&str> = desc[open + 1..close]
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                assert!(
                    !listed.is_empty(),
                    "{parent} subcommand list is empty: {desc:?}"
                );

                let mut sub = root.find_subcommand(parent).unwrap().clone();
                let sub_help = sub.render_help().to_string();
                let real_subs: BTreeSet<String> = parse_commands(&sub_help)
                    .into_iter()
                    .map(|(name, _)| name)
                    .filter(|name| name != "help")
                    .collect();
                for name in listed {
                    assert!(
                        real_subs.contains(name),
                        "{parent} --help summary lists {name:?}, which is not in `footnote {parent} --help` ({real_subs:?})"
                    );
                }
            }

            #[cfg(all(feature = "library", feature = "memory", feature = "code"))]
            {
                let visible_cmds: BTreeSet<String> = parsed
                    .into_iter()
                    .map(|(name, _)| name)
                    .filter(|name| name != "help")
                    .collect();
                let groups_start = help
                    .find("Product groups:")
                    .expect("missing Product groups: section in --help");
                let mut group_vec = Vec::new();
                for line in help[groups_start..].lines().skip(1) {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Some((_, rest)) = line.split_once(':') else {
                        continue;
                    };
                    for item in rest.split(',') {
                        let trimmed = item.trim();
                        if let Some(cmd) = trimmed.split_whitespace().next() {
                            group_vec.push(cmd.to_string());
                        }
                    }
                }
                let group_cmds: BTreeSet<String> = group_vec.iter().cloned().collect();
                assert_eq!(
                    group_vec.len(),
                    group_cmds.len(),
                    "duplicate command found in Product groups: {group_vec:?}"
                );
                assert_eq!(
                    group_cmds, visible_cmds,
                    "Product groups mismatch visible top-level commands"
                );
            }
        });
    }

    #[test]
    fn output_search_flag_conflicts() {
        assert!(parse(&["output", "h-0123456789ab", "--search", "x", "--grep", "y"]).is_err());
        assert!(parse(&["output", "h-0123456789ab", "--regex"]).is_err());
    }

    #[cfg(feature = "memory")]
    #[test]
    fn memory_clean_merge_flag_conflicts() {
        assert!(parse(&["memory-clean", "--approve", "all"]).is_err());
        assert!(parse(&["memory-clean", "--merge", "--scheduled"]).is_err());
        assert!(parse(&["memory-clean", "--merge", "--approve", "all", "--dry-run"]).is_err());
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_index_deep_flag_conflicts() {
        assert!(parse(&["code-index", ".", "--yes"]).is_err());
        assert!(parse(&["code-index", ".", "--deep", "--yes", "--no-install"]).is_err());
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_unsafe_parses_default_and_root() {
        let cli = parse(&["code-unsafe"]).expect("code-unsafe without --root");
        assert!(matches!(cli.command, Action::CodeUnsafe { root: None }));

        let cli = parse(&["code-unsafe", "--root", "/tmp/c-proj"]).expect("code-unsafe --root");
        match cli.command {
            Action::CodeUnsafe { root } => {
                assert_eq!(root, Some(PathBuf::from("/tmp/c-proj")));
            }
            _ => panic!("expected Action::CodeUnsafe"),
        }
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_boundaries_parses_default_root_and_migrated() {
        let cli = parse(&["code-boundaries"]).expect("code-boundaries without flags");
        assert!(matches!(
            cli.command,
            Action::CodeBoundaries {
                root: None,
                ref migrated
            } if migrated.is_empty()
        ));

        let cli = parse(&[
            "code-boundaries",
            "--root",
            "/tmp/c-proj",
            "--migrated",
            "src/a.c",
            "--migrated",
            "src/b.c",
        ])
        .expect("code-boundaries with --root and --migrated");
        match cli.command {
            Action::CodeBoundaries { root, migrated } => {
                assert_eq!(root, Some(PathBuf::from("/tmp/c-proj")));
                assert_eq!(migrated, vec!["src/a.c", "src/b.c"]);
            }
            _ => panic!("expected Action::CodeBoundaries"),
        }
    }
}
