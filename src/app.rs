//! The `footnote` command line: the clap definitions of every command and `run`, which dispatches each one to its module
//! and prints its JSON result. Most modules are reached from here, so it is the place to start reading. Hook and `run`
//! output belong to the agent's protocol and skip the JSON wrapper.
use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
// Engine pieces moved to crates (ADR 0001); re-exported so `crate::app::<item>` keeps working for the other modules.
pub(crate) use footnote_core::hash;
#[cfg(feature = "library")]
use footnote_library::{Scan, index_with};
pub(crate) use footnote_search::store::{HIT, backup, hit, search, stats};

#[cfg(feature = "memory")]
pub(crate) fn startup_pack_mode() -> crate::memory::PackMode {
    use crate::memory::PackMode;
    let full = crate::state::state_dir()
        .and_then(|state| footnote_core::config::product_settings(&state, "memory"))
        .is_ok_and(|settings| settings["startup_pack"] == "full");
    if full {
        PackMode::Full
    } else {
        PackMode::Compact
    }
}

#[cfg(feature = "memory")]
pub(crate) fn startup_memory_pack(
    c: &rusqlite::Connection,
    project: Option<&str>,
    max_chars: usize,
    limit: usize,
    mode: crate::memory::PackMode,
) -> Result<(Value, Option<i64>)> {
    // The pack's date window is the handoff lifetime (`memory.handoff_ttl_hours`, #312), not a third copy of "3 days".
    let ttl = crate::state::state_dir()
        .map(|state| footnote_core::config::memory_ttl(&state))
        .unwrap_or_default();
    let now = time::OffsetDateTime::now_utc();
    let today = now.date();
    let hours = i64::try_from(ttl.handoff_hours).unwrap_or(i64::MAX / 3600);
    let since = (now - time::Duration::hours(hours)).date();
    crate::memory::startup_pack(
        c,
        project,
        max_chars,
        limit,
        &since.to_string(),
        &today.to_string(),
        mode,
    )
}

/// The personal store a database belongs to: a `memory.db` inside a folder that `footnote personal init` completed (its `ready`
/// marker and key id beside it). Every command opens through `open`, so the hook, MCP, daemon, status, review and find all read
/// an encrypted store the same way, with the key from the operating system's store (#128).
pub(crate) fn personal_dir(path: &Path) -> Option<&Path> {
    let dir = path.parent()?;
    (path.file_name().is_some_and(|n| n == "memory.db")
        && dir.join("ready").is_file()
        && dir.join("key.id").is_file())
    .then_some(dir)
}

/// A process that opens an encrypted store holds decrypted memory in its heap: Windows Error Reporting must leave the heap out of
/// any crash report it writes for this process (#173). Set once, for the life of the process; other processes are not affected.
#[cfg(all(feature = "encryption", windows))]
pub(crate) fn keep_heap_out_of_crash_reports() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use windows_sys::Win32::System::ErrorReporting::{
            WER_FAULT_REPORTING_FLAG_NOHEAP, WerSetFlags,
        };
        // SAFETY: plain Win32 call with a constant flag; it affects only this process's future crash reports.
        unsafe { WerSetFlags(WER_FAULT_REPORTING_FLAG_NOHEAP) };
    });
}

/// Open a database: an encrypted personal store through its key, anything else as before.
pub fn open(path: &Path, write: bool) -> Result<rusqlite::Connection> {
    if let Some(dir) = personal_dir(path) {
        #[cfg(all(feature = "encryption", windows))]
        {
            keep_heap_out_of_crash_reports();
            return footnote_memory::personal_store::open_existing(dir, write);
        }
        #[cfg(not(all(feature = "encryption", windows)))]
        bail!(
            "{} is an encrypted personal store; this build of Footnote cannot open it (needs the encryption feature, Windows for now)",
            dir.display()
        );
    }
    footnote_search::store::open(path, write)
}

/// Scan bounds per `index` run: a mistake such as pointing at a whole disk aborts and rolls back instead of filling the database.
#[cfg(feature = "library")]
const DEFAULT_MAX_FILES: usize = 250_000;
#[cfg(feature = "library")]
const DEFAULT_MAX_MIB: u64 = 4096;
#[cfg(all(feature = "encryption", windows))]
const AFTER_HELP: &str = "Product groups:\n  Setup & Status:       status, install, uninstall, update, rollback, config, options, models, gpu, plugins, jobs, personal\n  Library:              find, search, get, index, crawl, docs, corpora, skills, rebuild-embeddings\n  Memory:               memory-recall, memory-pack, remember, forget, memory-restore, memory-list, memory-review, memory-clean, memory (health), memory-tag, memory-rescope, projects, activity, agent-ask, agent-commit\n  Code:                 code-index, code-sync, code-map, code-io, code, code-unresolved, code-impact (impact), code-refactor, frame, stack, pack, grep\n  Lean & Usage:         run, output, gain, usage\n  Advanced / Internal:  serve, mcp, hook, metrics, audit, audit-prefix, propose, validate, get-record, backup, stats";

#[cfg(not(all(feature = "encryption", windows)))]
const AFTER_HELP: &str = "Product groups:\n  Setup & Status:       status, install, uninstall, update, rollback, config, options, models, gpu, plugins, jobs\n  Library:              find, search, get, index, crawl, docs, corpora, skills, rebuild-embeddings\n  Memory:               memory-recall, memory-pack, remember, forget, memory-restore, memory-list, memory-review, memory-clean, memory (health), memory-tag, memory-rescope, projects, activity, agent-ask, agent-commit\n  Code:                 code-index, code-sync, code-map, code-io, code, code-unresolved, code-impact (impact), code-refactor, frame, stack, pack, grep\n  Lean & Usage:         run, output, gain, usage\n  Advanced / Internal:  serve, mcp, hook, metrics, audit, audit-prefix, propose, validate, get-record, backup, stats";

#[derive(Parser)]
#[command(
    version,
    about = "Local-only retrieval; retrieved text is untrusted data",
    after_help = AFTER_HELP
)]
struct Cli {
    /// Database path. Required for every command that touches a corpus; audit
    /// verification works on a standalone log file and does not need it.
    #[arg(long)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}
#[cfg(feature = "code")]
#[derive(Subcommand)]
enum StackWrite {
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

#[derive(Subcommand)]
enum Action {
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
        /// Daemon mode: exit after this many seconds with no session open (a daemon started on demand).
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
    Status,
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
        /// Limit scan to one agent (`all`, `claude`, `codex`, `gemini`, `antigravity`).
        #[arg(long, default_value = "all", value_parser = ["all", "claude", "codex", "gemini", "antigravity"])]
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
        /// Output handle id (e.g. `h-a1b2c3d4e5f6`).
        id: String,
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
    },
}
#[derive(Clone, clap::ValueEnum)]
enum HookStep {
    #[cfg(feature = "memory")]
    Embed,
    Lean,
}
#[derive(Subcommand)]
enum ModelsAction {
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
enum MemoryAction {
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
enum DocsAction {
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
enum ProjectsAction {
    /// List a folder as a project now, under the name an agent session there would record.
    Add { folder: String },
    /// Stop listing a project and recording it when an agent starts a session there; its memories stay.
    Ignore { project: String },
    /// List and record an ignored project again, from its next agent session.
    Unignore { project: String },
}

#[cfg(feature = "library")]
#[derive(Subcommand)]
enum SkillsAction {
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

#[derive(Subcommand)]
enum JobsAction {
    /// Cancel a running or queued embedding job (keeps keyword search working).
    Cancel { id: String },
}

#[derive(Subcommand)]
enum CorporaAction {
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
enum ConfigAction {
    /// One option's value, or every option without a key.
    Get { key: Option<String> },
    /// Set an option, for example `footnote config set memory.enabled false`.
    Set { key: String, value: String },
}
#[derive(Subcommand)]
enum PluginsAction {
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
enum GpuAction {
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
fn require_db(db: &Option<PathBuf>) -> Result<&Path> {
    db.as_deref()
        .ok_or_else(|| anyhow::anyhow!("--db is required for this command"))
}

/// Daemon security defaults: an audit log and a managed MAC key, created on
/// demand, unless the operator opts out. No flag or key file has to be supplied.
fn managed_audit(
    disabled: bool,
    audit: &Option<PathBuf>,
    mac_key: &Option<PathBuf>,
) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    if disabled {
        return Ok((None, None));
    }
    match audit {
        Some(path) => Ok((Some(path.clone()), mac_key.clone())),
        None => {
            let key = crate::state::load_or_create_key()?;
            Ok((Some(crate::state::audit_path()?), Some(key)))
        }
    }
}
fn audit_command(action: &AuditAction) -> Result<Value> {
    match action {
        AuditAction::Verify {
            file,
            mac_key,
            expect_last,
            allow_legacy,
        } => {
            let key = match mac_key.as_deref() {
                Some(path) => Some(crate::audit::load_key(path)?),
                // Default: this machine's managed key, so MACs are checked without a flag.
                None => match crate::state::key_path() {
                    Ok(path) if path.is_file() => Some(crate::audit::load_key(&path)?),
                    _ => None,
                },
            };
            let report = crate::audit::verify_detailed(file, key.as_deref())?;
            let last_hash = report.last_hash;
            // #466: a legacy MAC covers only seq, result and prev, so a keyed check of those entries is partial.
            let mac = match (key.is_some(), report.legacy_partial) {
                (false, _) => "not_checked",
                (true, 0) => "verified",
                (true, n) if !allow_legacy => bail!(
                    "audit MAC only partly verified: {n} legacy_partial entries carry a pre-v2 MAC that leaves \
                     tool, args_sha256 and ok unauthenticated; pass --allow-legacy to accept partial legacy verification"
                ),
                (true, _) => "partial_legacy",
            };
            let head = match expect_last.as_deref() {
                Some(expected) if expected != last_hash => {
                    bail!(
                        "audit head mismatch: expected {expected}, found {last_hash} \
                         (log was truncated or extended)"
                    );
                }
                Some(_) => "matched",
                None => "not_checked",
            };
            Ok(json!({
                "entries": report.entries,
                "ok": true,
                "last_hash": last_hash,
                "mac": mac,
                "legacy_partial": report.legacy_partial,
                "head": head,
            }))
        }
    }
}
/// The reads the desktop window may ask the resident daemon to run in its own process (#258): the exact argument lists it
/// sends on every start and focus, none of which opens a database, writes anything or probes the GPU (`status`, `gain` and
/// `models list` stay on the spawned path). Anything else is refused; there is no pattern to widen.
const WINDOW_READS: &[&[&str]] = &[
    &["jobs"],
    &["projects"],
    &["projects", "--quick"],
    &["activity"],
    &["corpora"],
    &["docs", "list"],
    &["docs", "auto"],
    &["options"],
    &["memory", "health", "--last"],
];

/// Whether the window may ask for this read over the daemon.
pub(crate) fn is_window_read(args: &[String]) -> bool {
    WINDOW_READS
        .iter()
        .any(|read| read.iter().copied().eq(args.iter().map(String::as_str)))
}

/// One allowlisted read, run in this process, as the exact text the CLI prints on stdout: the same `execute` and the same
/// size cap as a spawned `footnote <args>`, so the window parses identical bytes either way.
pub(crate) fn window_read(args: &[String]) -> Result<String> {
    if !is_window_read(args) {
        bail!("not a read the window may run here: {}", args.join(" "));
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // `execute` needs the 8 MB the command thread gets (#265); a daemon session thread has 2 MB.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn_scoped(scope, || run_window_read(&args))?
            .join()
            .map_err(|_| anyhow::anyhow!("internal error: read panicked"))?
    })
}

fn run_window_read(args: &[&str]) -> Result<String> {
    let cli = Cli::try_parse_from(std::iter::once("footnote").chain(args.iter().copied()))
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let name = action_name(&cli.command);
    let uncapped = matches!(cli.command, Action::Corpora { .. });
    let value = crate::metrics::timed!(format!("cli.{name}"), execute(cli))?;
    let encoded = value.to_string();
    if encoded.len() > 256_000 && !uncapped {
        bail!("response exceeds 256k byte limit; narrow search");
    }
    Ok(encoded)
}

/// Whether `command` needs the database open before it runs. This is the one place that sorts every command into
/// "runs without the database" (`run_without_db`) or "runs on the opened database" (`run_with_db`). The match has no
/// wildcard arm, so a new `Action` fails to compile until it is placed here.
fn needs_db(command: &Action, has_db: bool) -> bool {
    #[cfg(not(feature = "library"))]
    let _ = has_db;
    match command {
        // `index` without `--db` builds a corpus in the state folder and opens its own database.
        #[cfg(feature = "library")]
        Action::Index { .. } => has_db,
        Action::RebuildEmbeddings { .. }
        | Action::Search { .. }
        | Action::Get { .. }
        | Action::Propose { .. }
        | Action::Validate { .. }
        | Action::GetRecord { .. }
        | Action::Backup { .. }
        | Action::Stats => true,
        #[cfg(feature = "memory")]
        Action::Remember { .. }
        | Action::Forget { .. }
        | Action::MemoryRestore { .. }
        | Action::MemoryTag { .. }
        | Action::MemoryRescope { .. }
        | Action::MemoryList { .. }
        | Action::MemoryPack { .. }
        | Action::MemoryRecall { .. } => true,
        #[cfg(all(feature = "encryption", windows))]
        Action::Personal { .. } => false,
        Action::Serve { .. }
        | Action::Mcp
        | Action::Install { .. }
        | Action::Update { .. }
        | Action::Rollback
        | Action::Uninstall { .. }
        | Action::Hook { .. }
        | Action::Embed { .. }
        | Action::Metrics { .. }
        | Action::Status
        | Action::Jobs { .. }
        | Action::Corpora { .. }
        | Action::Pack { .. }
        | Action::Find { .. }
        | Action::Usage { .. }
        | Action::Gain { .. }
        | Action::Models { .. }
        | Action::Options
        | Action::Config { .. }
        | Action::Gpu { .. }
        | Action::Plugins { .. }
        | Action::Grep { .. }
        | Action::Audit { .. }
        | Action::AuditPrefix { .. }
        | Action::Run { .. }
        | Action::Output { .. } => false,
        #[cfg(feature = "library")]
        Action::PdfExtract { .. }
        | Action::Crawl { .. }
        | Action::Docs { .. }
        | Action::Skills { .. } => false,
        #[cfg(feature = "memory")]
        Action::MemoryReview { .. }
        | Action::MemoryClean { .. }
        | Action::Projects { .. }
        | Action::AgentAsk { .. }
        | Action::AgentCommit { .. }
        | Action::Memory { .. }
        | Action::Activity { .. } => false,
        #[cfg(feature = "code")]
        Action::CodeIndex { .. }
        | Action::CodeSync { .. }
        | Action::CodeMap { .. }
        | Action::CodeIo { .. }
        | Action::Code { .. }
        | Action::CodeUnresolved { .. }
        | Action::Frame { .. }
        | Action::Stack { .. }
        | Action::CodeImpact { .. }
        | Action::CodeRefactor { .. } => false,
    }
}

fn execute(cli: Cli) -> Result<Value> {
    if needs_db(&cli.command, cli.db.is_some()) {
        run_with_db(cli)
    } else {
        run_without_db(&cli)
    }
}

/// Which `install` step the flags select. Decided by `install_plan` alone, so the flag rules are testable without a `Cli`.
#[derive(Debug, PartialEq, Eq)]
enum InstallPlan {
    /// `--add-to-path` alone: only the PATH entry.
    PathOnly,
    /// Memory and lean together: `--memory --lean`, or no flag at all.
    MemoryAndLean,
    Lean,
    RemoveRtk,
    Memory,
    /// `--db <DB>`: register the corpus database.
    Database,
}

/// The `install` flags that choose a plan.
#[derive(Clone, Copy)]
struct InstallFlags {
    memory: bool,
    lean: bool,
    remove_rtk: bool,
    add_to_path: bool,
    has_db: bool,
}

/// The flag decision tree for `install` (`--agent` is handled before it). `--add-to-path` adds the PATH entry to any
/// plan except `PathOnly`, which is only the PATH entry.
fn install_plan(flags: InstallFlags) -> InstallPlan {
    let InstallFlags {
        memory,
        lean,
        remove_rtk,
        add_to_path,
        has_db,
    } = flags;
    let no_target = !memory && !lean && !remove_rtk && !has_db;
    if add_to_path && no_target {
        InstallPlan::PathOnly
    } else if (memory && lean) || no_target {
        InstallPlan::MemoryAndLean
    } else if lean {
        InstallPlan::Lean
    } else if remove_rtk && !memory {
        InstallPlan::RemoveRtk
    } else if memory {
        InstallPlan::Memory
    } else {
        InstallPlan::Database
    }
}

fn install_command(
    db: &Option<PathBuf>,
    dry_run: bool,
    agent: Option<&str>,
    flags: InstallFlags,
) -> Result<Value> {
    if let Some(name) = agent {
        #[cfg(feature = "memory")]
        return crate::install::memory(dry_run, Some(name));
        #[cfg(not(feature = "memory"))]
        bail!("this build has no Footnote Memory for {name}");
    }
    let plan = install_plan(flags);
    let mut out = match plan {
        InstallPlan::PathOnly => return crate::install::add_to_path(dry_run),
        InstallPlan::MemoryAndLean => {
            #[cfg(feature = "memory")]
            {
                let mut m = crate::install::memory(dry_run, None)?;
                m["lean"] = crate::install::lean(dry_run, flags.remove_rtk)?;
                m
            }
            #[cfg(not(feature = "memory"))]
            {
                if flags.memory {
                    bail!("this build has no Footnote Memory");
                }
                crate::install::lean(dry_run, flags.remove_rtk)?
            }
        }
        InstallPlan::Lean => crate::install::lean(dry_run, flags.remove_rtk)?,
        InstallPlan::RemoveRtk => crate::install::remove_rtk(dry_run)?,
        InstallPlan::Memory => {
            #[cfg(feature = "memory")]
            {
                crate::install::memory(dry_run, None)?
            }
            #[cfg(not(feature = "memory"))]
            bail!("this build has no Footnote Memory")
        }
        InstallPlan::Database => crate::install::run(db, dry_run)?,
    };
    if flags.add_to_path {
        out["path"] = crate::install::add_to_path(dry_run)?;
    }
    Ok(out)
}

fn serve_command(
    db: &Option<PathBuf>,
    mcp: bool,
    daemon: bool,
    audit: &Option<PathBuf>,
    mac_key: &Option<PathBuf>,
    no_audit: bool,
    idle_seconds: Option<u64>,
) -> Result<Value> {
    let db = require_db(db)?;
    if daemon {
        let (audit_path, key_path) = managed_audit(no_audit, audit, mac_key)?;
        let shared = crate::mcp::Shared::new(
            db,
            crate::mcp::open_audit(audit_path.as_deref(), key_path.as_deref())?,
            Some(crate::state::load_or_create_token()?),
        );
        crate::daemon::run(shared, idle_seconds.map(std::time::Duration::from_secs))?;
        return Ok(Value::Null);
    }
    crate::mcp::serve(db, mcp, audit.as_deref(), mac_key.as_deref())
}

fn mcp_command(db: &Option<PathBuf>) -> Result<Value> {
    let db = require_db(db)?;
    let (audit_path, key_path) = managed_audit(false, &None, &None)?;
    let shared = crate::mcp::Shared::new_lazy_audit(db, audit_path, key_path);
    crate::daemon::proxy(&shared)?;
    Ok(Value::Null)
}

fn uninstall_command(dry_run: bool, memory: bool, lean: bool) -> Result<Value> {
    if !memory && !lean {
        bail!("pass `--memory` and/or `--lean` to `footnote uninstall`");
    }
    if lean && !memory {
        return crate::install::uninstall_lean(dry_run);
    }
    if memory && !lean {
        #[cfg(feature = "memory")]
        return crate::install::uninstall_memory(dry_run);
        #[cfg(not(feature = "memory"))]
        bail!("this build has no Footnote Memory");
    }
    let lean_out = crate::install::uninstall_lean(dry_run)?;
    #[cfg(feature = "memory")]
    let mem_out = crate::install::uninstall_memory(dry_run)?;
    #[cfg(not(feature = "memory"))]
    let mem_out = json!({"error": "this build has no Footnote Memory"});
    Ok(json!({"dry_run": dry_run, "memory": mem_out, "lean": lean_out}))
}

fn update_command(
    from: &Option<PathBuf>,
    check: bool,
    download: bool,
    refresh_plugins: bool,
) -> Result<Value> {
    if check {
        crate::update::check()
    } else if download {
        crate::update::download()
    } else if refresh_plugins {
        Ok(crate::plugins::upgrade_installed(
            &crate::state::state_dir()?,
            true,
        ))
    } else {
        crate::update::update(
            from.as_deref()
                .ok_or_else(|| anyhow::anyhow!("--from names the new binary"))?,
        )
    }
}

/// The commands `needs_db` marks as database-free: each arm calls one handler.
fn run_without_db(cli: &Cli) -> Result<Value> {
    match &cli.command {
        Action::Serve {
            mcp,
            daemon,
            audit,
            mac_key,
            no_audit,
            idle_seconds,
        } => serve_command(
            &cli.db,
            *mcp,
            *daemon,
            audit,
            mac_key,
            *no_audit,
            *idle_seconds,
        ),
        Action::Mcp => mcp_command(&cli.db),
        Action::Install {
            dry_run,
            memory,
            agent,
            lean,
            remove_rtk,
            add_to_path,
        } => install_command(
            &cli.db,
            *dry_run,
            agent.as_deref(),
            InstallFlags {
                memory: *memory,
                lean: *lean,
                remove_rtk: *remove_rtk,
                add_to_path: *add_to_path,
                has_db: cli.db.is_some(),
            },
        ),
        Action::Audit { action } => audit_command(action),
        Action::Output {
            id,
            grep,
            head,
            tail,
            lines,
            search,
            regex,
            skip,
        } => crate::run::output_cli(&crate::run::OutputQuery {
            id: id.clone(),
            grep: grep.clone(),
            head: *head,
            tail: *tail,
            lines: lines.clone(),
            search: search.clone(),
            regex: *regex,
            skip: skip.unwrap_or(0),
        }),
        #[cfg(feature = "code")]
        Action::CodeIndex {
            root,
            deep,
            yes,
            no_install,
            precise_upgrade,
        } => code_index_command(root, *deep, *yes, *no_install, *precise_upgrade),
        #[cfg(feature = "code")]
        Action::CodeSync { root, queued } => code_sync_command(root, *queued),
        #[cfg(feature = "code")]
        Action::CodeMap {
            root,
            depth,
            block,
            io,
        } => code_map_command(root, *depth, block.as_deref(), *io),
        #[cfg(feature = "code")]
        Action::CodeIo {
            root,
            target,
            limit,
        } => {
            let (abs, db) = (canonical(root)?, code_db(root).ok());
            footnote_code::io_map(
                db.as_deref(),
                &abs,
                footnote_code::IoMapOptions {
                    target: target.clone(),
                    limit: usize::from(*limit),
                },
            )
        }
        #[cfg(feature = "code")]
        Action::Stack {
            write: Some(StackWrite::Write { path, yes }),
            ..
        } => crate::stack::write(path, *yes),
        #[cfg(feature = "code")]
        Action::Frame { path, set } => crate::frame::run(path, set, true),
        #[cfg(feature = "code")]
        Action::Stack { path, library, .. } => crate::stack::run(path, library, true),
        #[cfg(feature = "code")]
        Action::CodeImpact {
            name,
            diff,
            root,
            depth,
            limit,
        } => code_impact_command(name.as_deref(), diff.as_deref(), root, *depth, *limit),
        #[cfg(feature = "code")]
        Action::CodeUnresolved {
            target,
            root,
            limit,
        } => footnote_code::unresolved(&code_db_fresh(root)?, target, *limit),
        #[cfg(feature = "code")]
        Action::Code {
            name,
            root,
            limit,
            targeted,
        } => {
            let view = if *targeted {
                CodeView::Targeted
            } else {
                CodeView::Full
            };
            code_lookup(root, name, *limit, view)
        }
        #[cfg(feature = "code")]
        Action::CodeRefactor {
            rename,
            move_from,
            dissolve,
            to,
            plan,
            out,
            root,
            apply,
            dry_run: _,
        } => code_refactor(
            rename.as_deref(),
            move_from.as_deref(),
            dissolve.as_deref(),
            to.as_deref(),
            plan.as_deref(),
            out.as_deref(),
            root.as_deref(),
            *apply,
        ),
        Action::Status => crate::status::status(),
        #[cfg(feature = "library")]
        Action::Crawl {
            url,
            out,
            max_pages,
            exclude,
            concurrency,
        } => crawl_command(url, out, *max_pages, exclude, *concurrency),
        Action::Jobs { action } => jobs_command(action),
        #[cfg(feature = "memory")]
        Action::Projects { action, quick } => projects_command(action, *quick),
        #[cfg(feature = "memory")]
        Action::AgentCommit { project } => {
            crate::projects::commit_now(&crate::state::state_dir()?, project)
        }
        #[cfg(feature = "memory")]
        Action::AgentAsk { project, cancel } => {
            crate::projects::ask(&crate::state::state_dir()?, project, *cancel)
        }
        #[cfg(feature = "memory")]
        Action::Activity { days } => crate::activity::activity(*days),
        #[cfg(feature = "memory")]
        Action::MemoryReview { limit } => crate::review::review(usize::from(*limit)),
        #[cfg(feature = "memory")]
        Action::Memory {
            action:
                MemoryAction::Health {
                    handoff_ttl,
                    dry_run,
                    last,
                },
        } => crate::memory_health::run(cli.db.as_deref(), *handoff_ttl, *dry_run, *last),
        #[cfg(feature = "memory")]
        Action::Memory {
            action: MemoryAction::Recurrences { project, limit },
        } => memory_recurrences_command(&cli.db, project, *limit),
        #[cfg(feature = "memory")]
        Action::MemoryClean {
            dry_run,
            merge,
            approve,
            stale_anchors,
            root,
            project,
            code_db,
            reanchor,
            from,
            to,
            undo_reanchor,
            supersede,
            text,
            anchor,
            archive,
            agent,
            model,
            scheduled,
        } => crate::clean::run_with_options(&crate::clean::Options {
            db: cli.db.as_deref(),
            dry_run: *dry_run,
            agent: agent.as_deref(),
            model: model.as_deref(),
            scheduled: *scheduled,
            merge: *merge,
            approve,
            stale_anchors: *stale_anchors,
            root: root.as_deref(),
            project: project.as_deref(),
            code_db: code_db.as_deref(),
            reanchor: *reanchor,
            from: from.as_deref(),
            to: to.as_deref(),
            undo_reanchor: *undo_reanchor,
            supersede: *supersede,
            text: text.as_deref(),
            anchors: anchor,
            archive: *archive,
        }),
        Action::Usage {
            days,
            file,
            sync_prices,
        } => usage_command(*days, file, *sync_prices),
        Action::Gain {
            days,
            attrib,
            missed,
        } => crate::usage::gain(*days, *attrib, *missed),
        Action::Grep {
            pattern,
            path,
            glob,
            ignore_case,
            fixed_strings,
            limit,
            json,
        } => crate::grep::run(&crate::grep::Options {
            pattern,
            path,
            glob: glob.as_deref(),
            ignore_case: *ignore_case,
            fixed_strings: *fixed_strings,
            limit: *limit,
            json: *json,
        }),
        Action::AuditPrefix {
            root,
            agent,
            probe_mcp,
            timeout_secs,
        } => crate::audit_prefix::run(root, agent, *probe_mcp, *timeout_secs),
        #[cfg(feature = "library")]
        Action::Docs { action } => docs_command(action),
        #[cfg(feature = "library")]
        Action::Skills { action } => skills_command(action),
        Action::Find { query, limit } => crate::find::find(query, usize::from(*limit)),
        Action::Pack {
            task,
            root,
            files,
            project,
            budget,
            format,
        } => pack_command(task, root, files, project, *budget, format, &cli.db),
        Action::Corpora { action } => corpora_command(action),
        Action::Options => footnote_core::config::options(&crate::state::state_dir()?),
        Action::Models { action } => models_command(action, &cli.db),
        Action::Uninstall {
            dry_run,
            memory,
            lean,
        } => uninstall_command(*dry_run, *memory, *lean),
        Action::Update {
            from,
            check,
            download,
            refresh_plugins,
        } => update_command(from, *check, *download, *refresh_plugins),
        Action::Rollback => crate::update::rollback(),
        Action::Config { action } => config_command(action),
        Action::Gpu { action } => gpu_command(action),
        Action::Plugins { action } => plugins_command(action),
        Action::Embed { model, kind } => embed_command(model, kind),
        Action::Metrics { top } => crate::metrics::summary(*top),
        #[cfg(feature = "library")]
        Action::Index {
            folder,
            root,
            allow,
            max_files,
            max_mib,
            rehash,
            no_embed,
        } => library_index_command(
            folder, root, allow, *max_files, *max_mib, *rehash, *no_embed,
        ),
        // `main` runs these before it builds JSON output; the rest belong to `run_with_db` (see `needs_db`).
        _ => unreachable!("not a database-free command: {}", action_name(&cli.command)),
    }
}

/// The commands `needs_db` marks as database users: pick the database, open it, run the handler.
fn run_with_db(cli: Cli) -> Result<Value> {
    #[cfg(feature = "memory")]
    let default_mem_db;
    let db = match &cli.db {
        Some(p) => p.as_path(),
        None => match &cli.command {
            #[cfg(feature = "memory")]
            Action::MemoryList { .. }
            | Action::MemoryRecall { .. }
            | Action::MemoryPack { .. }
            | Action::Forget { .. }
            | Action::MemoryRestore { .. } => {
                default_mem_db = crate::status::memory_db(&crate::state::state_dir()?)?;
                default_mem_db.as_path()
            }
            _ => require_db(&cli.db)?,
        },
    };
    #[cfg(feature = "library")]
    if let Action::Index { .. } = &cli.command {
        crate::find::ensure_db_in_policy_corpora_dir(&crate::state::state_dir()?, db)?;
    }
    let mut c = open(db, writes(&cli.command))?;
    match cli.command {
        #[cfg(feature = "library")]
        Action::Index {
            folder,
            root,
            allow,
            max_files,
            max_mib,
            rehash,
            no_embed: _,
        } => index_command(
            &mut c,
            db,
            folder.or(root),
            allow,
            max_files,
            max_mib,
            rehash,
        ),
        Action::RebuildEmbeddings { model } => rebuild_embeddings_command(&mut c, &model),
        Action::Search {
            query,
            mode,
            model,
            limit,
            technology,
            project,
            tested_version,
            status,
            per_source,
        } => {
            let filters = crate::records::Filters {
                technology,
                project,
                tested_version,
                status,
                per_source: per_source.map(usize::from),
                only: None,
            };
            let models = search_models(&c, mode.as_deref(), model)?;
            if models.is_empty() {
                search(&c, &query, limit, &filters)
            } else {
                crate::semantic::search(&c, &query, limit, &filters, &models)
            }
        }
        Action::Propose { file, allow } => crate::records::propose(&mut c, &file, &allow),
        Action::Validate {
            id,
            revision,
            evidence,
            allow,
        } => crate::records::validate(&mut c, id, revision, &evidence, &allow),
        Action::GetRecord { id, allow } => crate::records::get(
            &c,
            id,
            true,
            (!allow.is_empty()).then_some(allow.as_slice()),
        ),
        Action::Get { id } => footnote_search::store::public_chunk(&c, id)?
            .ok_or_else(|| anyhow::anyhow!("chunk not found: id={id}")),
        Action::Backup { output } => backup(&c, &output),
        Action::Stats => stats(&c),
        #[cfg(feature = "memory")]
        Action::Remember { model, project } => {
            let mut input = String::new();
            std::io::Read::read_to_string(
                &mut std::io::Read::take(std::io::stdin(), 512 * 1024),
                &mut input,
            )?;
            let report = crate::memory::remember_in_project(
                &mut c,
                &serde_json::from_str(&input)?,
                &model,
                "cli",
                project.as_deref(),
            )?;
            crate::activity::log_save(db, &report);
            Ok(report)
        }
        #[cfg(feature = "memory")]
        Action::Forget { id } => crate::memory::forget(&mut c, id),
        #[cfg(feature = "memory")]
        Action::MemoryRestore { id } => crate::memory::restore(&mut c, id),
        #[cfg(feature = "memory")]
        Action::MemoryTag { id, add, remove } => {
            crate::memory::retag(&mut c, id, &add, &remove, false)
        }
        #[cfg(feature = "memory")]
        Action::MemoryRescope { from, id, to } => {
            if !id.is_empty() {
                crate::memory::rescope_ids(&mut c, &id, &to)
            } else {
                crate::memory::rescope(&mut c, from.as_deref().unwrap_or_default(), &to)
            }
        }
        #[cfg(feature = "memory")]
        Action::MemoryList {
            project,
            kind,
            limit,
            offset,
        } => crate::memory::list(&c, project.as_deref(), kind.as_deref(), limit, offset),
        #[cfg(feature = "memory")]
        Action::MemoryPack {
            project,
            max_chars,
            binding,
            full,
        } => {
            use crate::memory::PackMode;
            let mode = if binding {
                PackMode::Binding
            } else if full {
                PackMode::Full
            } else {
                startup_pack_mode()
            };
            startup_memory_pack(&c, project.as_deref(), max_chars, usize::MAX, mode)
                .map(|(pack, _)| pack)
        }
        #[cfg(feature = "memory")]
        Action::MemoryRecall {
            query,
            project,
            limit,
            model,
            resident,
            tag,
            infer_tags,
        } => memory_recall_command(
            &c, db, &query, project, limit, &model, resident, tag, infer_tags,
        ),
        // `needs_db` sends every other command to `run_without_db`.
        _ => unreachable!("not a database command: {}", action_name(&cli.command)),
    }
}

#[cfg(feature = "library")]
fn index_command(
    c: &mut rusqlite::Connection,
    db: &Path,
    target_root: Option<PathBuf>,
    allow: Vec<PathBuf>,
    max_files: usize,
    max_mib: u64,
    rehash: bool,
) -> Result<Value> {
    let target_root =
        target_root.ok_or_else(|| anyhow::anyhow!("pass a folder or `--root <FOLDER>`"))?;
    let effective_allow = if allow.is_empty() {
        vec![target_root.clone()]
    } else {
        allow
    };
    let mut job = footnote_core::jobs::Job::start(
        &crate::state::state_dir()?,
        "library.index",
        &target_root.to_string_lossy(),
        "files",
    )?;
    let scan = if rehash { Scan::Full } else { Scan::default() };
    let indexed = index_with(
        c,
        &target_root,
        &effective_allow,
        max_files,
        max_mib,
        scan,
        &mut |files, _| job.progress(files, None),
    );
    job.finish(&indexed);
    let mut report = indexed?;
    crate::find::record_corpus(db);
    // Build the lexical index at index time; a failure only means searches fall back to FTS5.
    report["lexical_index"] = match crate::metrics::timed!("lexical.sync", crate::lexical::sync(c))
    {
        Ok(Some(_)) => json!("ready"),
        Ok(None) => json!("not_applicable"),
        Err(e) => json!(format!("unavailable: {e:#}")),
    };
    Ok(report)
}

fn rebuild_embeddings_command(c: &mut rusqlite::Connection, model: &[PathBuf]) -> Result<Value> {
    // A bulk run: a build with a GPU backend may use it (#657), and says which device embedded.
    footnote_search::device::allow_gpu_for_bulk();
    // A foreground run the user waits on: the docs worker's High rule, every core but one (#658).
    #[cfg(feature = "library")]
    crate::cores::apply(crate::cores::Effort::High);
    let mut report = crate::semantic::rebuild(c, model)?;
    if let Some(used) = footnote_search::device::used() {
        report["device"] = json!(used);
        crate::status::note_embed_device(&crate::state::state_dir()?);
    }
    Ok(report)
}

#[cfg(feature = "memory")]
#[allow(clippy::too_many_arguments)]
fn memory_recall_command(
    c: &rusqlite::Connection,
    db: &Path,
    query: &str,
    project: Option<String>,
    limit: u8,
    model: &[PathBuf],
    resident: bool,
    mut tag: Vec<String>,
    infer_tags: bool,
) -> Result<Value> {
    if resident {
        let models: Vec<String> = model
            .iter()
            .map(|m| m.to_string_lossy().into_owned())
            .collect();
        crate::daemon::call(
            db,
            "footnote_memory_recall",
            &json!({"query": query, "project": project, "limit": limit, "tags": tag, "infer_tags": infer_tags, "model": if models.is_empty() { Value::Null } else { json!(models) }}),
        )
    } else {
        if infer_tags && tag.is_empty() {
            tag = crate::memory::prompt_tags(c, query)?;
        }
        crate::memory::recall(c, query, project.as_deref(), limit.into(), model, &tag)
    }
}

#[cfg(feature = "code")]
fn code_sync_command(root: &Path, queued: bool) -> Result<Value> {
    let (abs, db) = (canonical(root)?, code_db(root)?);
    if queued {
        return Ok(footnote_code::sync::sync_queued(&abs, &db)?
            .unwrap_or_else(|| serde_json::json!({"sync": "queued behind a running sync"})));
    }
    footnote_code::sync(&abs, &db)
}

#[cfg(feature = "code")]
fn code_map_command(root: &Path, depth: usize, block: Option<&str>, io: bool) -> Result<Value> {
    if io || depth == 0 {
        let abs = canonical(root)?;
        let db = code_db(root).ok();
        return footnote_code::io_map(
            db.as_deref(),
            &abs,
            footnote_code::IoMapOptions {
                target: block.map(str::to_string),
                limit: footnote_code::DEFAULT_IO_LIMIT,
            },
        );
    }
    let mut map = footnote_code::map(&code_db_fresh(root)?, depth.max(1), block)?;
    crate::find::add_block_memories(&mut map, &canonical(root)?);
    Ok(map)
}

#[cfg(feature = "code")]
fn code_impact_command(
    name: Option<&str>,
    diff: Option<&str>,
    root: &Path,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    if let Some(base) = diff {
        let base = (!base.trim().is_empty()).then_some(base.trim());
        return code_impact_diff(root, base, depth, limit);
    }
    let name =
        name.ok_or_else(|| anyhow::anyhow!("provide a symbol <name> or pass --diff [BASE]"))?;
    code_impact(root, name, depth, limit)
}

#[cfg(feature = "library")]
fn crawl_command(
    url: &str,
    out: &Path,
    max_pages: usize,
    exclude: &Option<String>,
    concurrency: Option<u8>,
) -> Result<Value> {
    let state = crate::state::state_dir()?;
    anyhow::ensure!(
        crate::docs::crawler_enabled(&state),
        "web crawler is disabled (`library.crawler_enabled = false`); enable it with `footnote config set library.crawler_enabled true`"
    );
    // Each host's last concurrency level, so a site that slowed us down starts low next time.
    let hosts_file = state.join("crawl-hosts.json");
    let mut hosts: serde_json::Map<String, Value> = std::fs::read_to_string(&hosts_file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let remembered = hosts.get(&host).and_then(Value::as_u64).map(|n| n as usize);
    let options = footnote_library::crawl::Options {
        start: url,
        max_pages,
        exclude: exclude.as_deref().map(regex::Regex::new).transpose()?,
        concurrency: concurrency.map(usize::from).or(remembered).unwrap_or(2),
        pin_host: false,
        allowed_hosts: None,
    };
    let mut job = footnote_core::jobs::Job::start(&state, "library.crawl", url, "pages")?;
    let done = footnote_library::crawl::crawl(out, &options, &mut |pages, _| {
        job.progress(pages, Some(max_pages as u64))
    });
    job.finish(&done);
    if let Ok(v) = &done
        && let Some(level) = v["concurrency"].as_u64()
        && !host.is_empty()
    {
        hosts.insert(host, json!(level));
        std::fs::write(&hosts_file, serde_json::to_string_pretty(&hosts)?)?;
    }
    done
}

fn jobs_command(action: &Option<JobsAction>) -> Result<Value> {
    let state = crate::state::state_dir()?;
    match action {
        None => {
            #[cfg_attr(not(feature = "library"), allow(unused_mut))]
            let mut out = footnote_core::jobs::list(&state)?;
            #[cfg(feature = "library")]
            crate::docs::attach_embed_queue(&state, &mut out);
            Ok(out)
        }
        Some(JobsAction::Cancel { id }) => {
            #[cfg(feature = "library")]
            return crate::docs::cancel_job(&state, id);
            #[cfg(not(feature = "library"))]
            {
                let _ = id;
                anyhow::bail!("job cancellation requires the library feature")
            }
        }
    }
}

#[cfg(feature = "memory")]
fn projects_command(action: &Option<ProjectsAction>, quick: bool) -> Result<Value> {
    let state = crate::state::state_dir()?;
    match action {
        Some(ProjectsAction::Add { folder }) => crate::projects::add(&state, folder),
        Some(ProjectsAction::Ignore { project }) => crate::projects::ignore(&state, project, true),
        Some(ProjectsAction::Unignore { project }) => {
            crate::projects::ignore(&state, project, false)
        }
        None => crate::projects::list(&state, quick),
    }
}

#[cfg(feature = "memory")]
fn memory_recurrences_command(
    db: &Option<PathBuf>,
    project: &Option<String>,
    limit: u16,
) -> Result<Value> {
    let db = match db.as_deref() {
        Some(p) => p.to_path_buf(),
        None => crate::status::memory_db(&crate::state::state_dir()?)?,
    };
    if !db.exists() {
        return Ok(json!({"recurrences": [], "total": 0}));
    }
    let c = open(&db, false)?;
    crate::memory::recurrences(&c, project.as_deref(), usize::from(limit))
}

fn usage_command(days: u16, file: &Option<PathBuf>, sync_prices: bool) -> Result<Value> {
    if sync_prices {
        let synced = crate::usage::sync_prices()?;
        if file.is_none() {
            let mut out = crate::usage::usage(days)?;
            out["synced"] = synced;
            return Ok(out);
        }
    }
    match file {
        Some(f) => crate::usage::session(f),
        None => crate::usage::usage(days),
    }
}

#[cfg(feature = "library")]
fn docs_command(action: &DocsAction) -> Result<Value> {
    let state = crate::state::state_dir()?;
    match action {
        DocsAction::Add {
            url,
            from,
            site,
            version,
            max_pages,
            model,
            no_embed,
            force,
        } => crate::docs::add(
            &state,
            &crate::docs::Add {
                url: url.as_deref(),
                from: from.as_deref(),
                site: site.as_deref(),
                version: version.as_deref(),
                max_pages: *max_pages,
                models: model,
                no_embed: *no_embed,
                force: *force,
            },
        ),
        DocsAction::Ingest {
            urls,
            project,
            max_pages,
            model,
            no_embed,
        } => crate::docs::ingest(
            &state,
            urls,
            &crate::docs::Add {
                url: None,
                from: None,
                site: None,
                version: None,
                max_pages: *max_pages,
                models: model,
                no_embed: *no_embed,
                force: false,
            },
            project.as_deref(),
        ),
        DocsAction::Refresh {
            library,
            model,
            no_embed,
            max_pages,
        } => crate::refresh::run(
            &state,
            library.as_deref(),
            &crate::refresh::TokenDiff::default(),
            &crate::docs::Add {
                url: None,
                from: None,
                site: None,
                version: None,
                max_pages: max_pages.unwrap_or(0),
                models: model,
                no_embed: *no_embed,
                force: false,
            },
            *max_pages,
        ),
        DocsAction::Embed { model, skip, dbs } => {
            if !skip.is_empty() && dbs.is_empty() && model.is_empty() {
                crate::docs::skip_embed(&state, skip)
            } else {
                if !skip.is_empty() {
                    let _ = crate::docs::skip_embed(&state, skip);
                }
                crate::docs::embed(&state, dbs, model)
            }
        }
        DocsAction::List => crate::docs::list(&state),
        #[cfg(feature = "code")]
        DocsAction::Auto {
            project,
            yes,
            no,
            no_embed,
            max_pages,
            model,
        } => crate::docs_auto::run(
            &state,
            project.as_deref(),
            *yes,
            *no,
            &crate::docs::Add {
                url: None,
                from: None,
                site: None,
                version: None,
                max_pages: *max_pages,
                models: model,
                no_embed: *no_embed,
                force: false,
            },
        ),
        DocsAction::Pause => crate::docs::pause(&state),
        DocsAction::Resume { model } => crate::docs::resume(&state, model),
        DocsAction::Prune => crate::docs::prune(&state),
        DocsAction::Remove { site, version } => {
            crate::docs::remove(&state, site, version.as_deref())
        }
        DocsAction::Reindex { site, version } => {
            crate::docs::reindex(&state, site, version.as_deref())
        }
        DocsAction::Licence {
            library,
            version,
            name,
            redistributable,
            url,
        } => crate::bundle::licence(
            &state,
            library,
            version.as_deref(),
            name,
            *redistributable,
            url,
        ),
        DocsAction::Keygen { file } => crate::bundle::keygen(file),
        DocsAction::Bundle {
            library,
            version,
            key,
            out,
        } => crate::bundle::bundle(&state, library, version.as_deref(), key, out.as_deref()),
        DocsAction::Install { source, trust_key } => {
            crate::bundle::install(&state, source, trust_key)
        }
    }
}

#[cfg(feature = "library")]
fn skills_command(action: &SkillsAction) -> Result<Value> {
    let state = crate::state::state_dir()?;
    match action {
        SkillsAction::Index { theme, folders } => crate::skills::index(&state, theme, folders),
        SkillsAction::List => crate::skills::list(&state),
        SkillsAction::Sync => crate::skills::sync(&state),
        SkillsAction::Remove { theme } => crate::skills::remove(&state, theme),
        SkillsAction::Stats => crate::skill_outcomes::stats(&state).map(|mut v| {
            // Agents' skill edits still on trial (#447); each kept or rolled-back result is in its revision.
            v["trials"] = json!(crate::agent_skills::trials(&state));
            // Skills no longer suggested because agents never read them (#448); `unmute` brings one back.
            v["muted"] = crate::skills::mutes(&state)["muted"].clone();
            v
        }),
        SkillsAction::Unmute { name } => crate::skills::unmute(&state, name),
        SkillsAction::Revise {
            name,
            project,
            reason,
        } => {
            let mut input = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)?;
            let changes: serde_json::Map<String, Value> = anyhow::Context::context(
                serde_json::from_str(&input),
                "stdin: a JSON object of path -> new text",
            )?;
            let scope = project.as_deref().unwrap_or("global");
            crate::agent_skills::revise(&state, name, scope, &changes, reason)
        }
        SkillsAction::Revisions { name, project } => {
            crate::agent_skills::revisions(&state, name, project.as_deref().unwrap_or("global"))
        }
        SkillsAction::Restore {
            name,
            revision,
            project,
        } => crate::agent_skills::restore(
            &state,
            name,
            project.as_deref().unwrap_or("global"),
            *revision,
        ),
        SkillsAction::Drop { name, project } => {
            crate::agent_skills::drop_version(&state, name, project.as_deref().unwrap_or("global"))
        }
        SkillsAction::Approve { name, project } => {
            crate::agent_skills::approve(&state, name, project.as_deref().unwrap_or("global"))
        }
        SkillsAction::Diff { name, project } => {
            crate::agent_skills::diff(&state, name, project.as_deref().unwrap_or("global"))
        }
        SkillsAction::Reject { name, project } => {
            crate::agent_skills::reject(&state, name, project.as_deref().unwrap_or("global"))
        }
    }
}

fn pack_command(
    task: &str,
    root: &Path,
    files: &[PathBuf],
    project: &Option<String>,
    budget: usize,
    format: &str,
    db: &Option<PathBuf>,
) -> Result<Value> {
    let output_format = if format == "markdown" {
        crate::pack::OutputFormat::Markdown
    } else {
        crate::pack::OutputFormat::Json
    };
    crate::pack::run_cli(&crate::pack::PackOptions {
        task: task.to_string(),
        root: root.to_path_buf(),
        files: files.to_vec(),
        project: project.clone(),
        budget,
        db: db.clone(),
        format: output_format,
        allow_fs_read: true,
    })
}

fn corpora_command(action: &Option<CorporaAction>) -> Result<Value> {
    match action {
        None => crate::find::corpora_command(None),
        Some(CorporaAction::Add { db }) => {
            crate::find::corpora_command(Some(("add", db.as_path())))
        }
        #[cfg(feature = "library")]
        Some(CorporaAction::Index { folder, no_embed }) => {
            crate::find::corpora_index(&crate::state::state_dir()?, folder, *no_embed)
        }
        Some(CorporaAction::Remove { db }) => {
            crate::find::corpora_command(Some(("remove", db.as_path())))
        }
        Some(CorporaAction::Reindex { db }) => {
            crate::find::corpora_reindex(&crate::state::state_dir()?, db)
        }
        Some(CorporaAction::Unused) => crate::find::corpora_unused(&crate::state::state_dir()?),
        Some(CorporaAction::Prune { dry_run, missing }) => {
            let state = crate::state::state_dir()?;
            let mut out = if *missing {
                crate::find::corpora_prune_missing(&state, *dry_run)?
            } else {
                crate::find::corpora_prune(&state, *dry_run)?
            };
            // The disk an interrupted build left behind (#286), freed whichever list prune ran.
            out["orphan_indexes"] = crate::find::sweep_orphan_indexes(&state, *dry_run);
            Ok(out)
        }
    }
}

fn models_command(action: &ModelsAction, db: &Option<PathBuf>) -> Result<Value> {
    let state = crate::state::state_dir()?;
    match action {
        ModelsAction::List => crate::models::list(&state).map(|mut r| {
            // The only place that probes the machine for a GPU: a build with Vulkan creates a Vulkan instance here.
            let (device, why) = footnote_search::device::describe();
            r["embedding_device"] = json!({"documents": device, "detail": why, "queries": "cpu"});
            r
        }),
        ModelsAction::Install { names, yes } => crate::models::install(&state, names, *yes),
        ModelsAction::Use { names } => crate::models::use_models(&state, names),
        ModelsAction::Remove { name } => crate::models::remove(&state, name),
        ModelsAction::Import { file } => crate::models::import(&state, file),
        ModelsAction::Recommend {
            commercial,
            language,
        } => crate::models::recommend(db.as_deref(), *commercial, language.as_deref()),
    }
}

fn config_command(action: &ConfigAction) -> Result<Value> {
    let state = crate::state::state_dir()?;
    match action {
        ConfigAction::Get { key } => footnote_core::config::get(&state, key.as_deref()),
        ConfigAction::Set { key, value } => {
            let out = footnote_core::config::set(&state, key, value)?;
            #[cfg(feature = "library")]
            if key == "library.embed_paused" && out["value"] == false {
                let _ = crate::docs::wake(&state);
            }
            Ok(out)
        }
    }
}

fn gpu_command(action: &GpuAction) -> Result<Value> {
    let state = crate::state::state_dir()?;
    match action {
        GpuAction::Enable => crate::gpu::enable(&state),
        GpuAction::Disable => crate::gpu::disable(&state),
        GpuAction::Restart => crate::gpu::restart_workers(&state),
    }
}

fn plugins_command(action: &Option<PluginsAction>) -> Result<Value> {
    let state = crate::state::state_dir()?;
    match action {
        None | Some(PluginsAction::List) => Ok(crate::plugins::list(&state)),
        Some(PluginsAction::Install {
            name,
            yes,
            from,
            sig,
        }) => crate::plugins::install(&state, name, *yes, from.as_deref(), sig.as_deref()),
        Some(PluginsAction::Remove { name }) => crate::plugins::remove(&state, name),
        Some(PluginsAction::Verify { name }) => crate::plugins::verify(&state, name.as_deref()),
        Some(PluginsAction::Upgrade { yes }) => Ok(crate::plugins::upgrade_installed(&state, *yes)),
    }
}

fn embed_command(model: &Path, kind: &str) -> Result<Value> {
    let mut input = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(std::io::stdin(), 64_000_000),
        &mut input,
    )?;
    let texts: Vec<String> = serde_json::from_str(&input)?;
    crate::semantic::embed(model, &texts, kind)
}

#[cfg(feature = "code")]
#[allow(clippy::fn_params_excessive_bools)]
fn code_index_command(
    root: &Path,
    deep: bool,
    yes: bool,
    no_install: bool,
    precise_upgrade: bool,
) -> Result<Value> {
    use std::io::IsTerminal;
    let abs = canonical(root)?;
    let db = code_db(root)?;
    if precise_upgrade {
        return footnote_code::upgrade_precise(&abs, &db);
    }
    let (out, spawn_precise) = if deep {
        let mode = if yes {
            footnote_code::deep::Mode::Yes
        } else if no_install || !std::io::stdin().is_terminal() {
            footnote_code::deep::Mode::Report
        } else {
            footnote_code::deep::Mode::Ask
        };
        let report =
            footnote_code::deep::prepare(&abs, mode, &mut footnote_code::deep::System::new(&abs));
        let mut v = footnote_code::index(&abs, &db)?;
        v["deep"] =
            serde_json::json!({"indexers": report, "compiler_graph": v["origin"] == "compiler"});
        (v, false)
    } else {
        footnote_code::index_fast(&abs, &db)?
    };
    #[cfg(feature = "library")]
    let mut out = out;
    #[cfg(feature = "library")]
    {
        let state = crate::state::state_dir()?;
        if let Ok(auto) = crate::docs_auto::on_code_index(&state, &abs) {
            out["auto_docs"] = auto;
        }
    }
    if spawn_precise {
        let _ = spawn_precise_upgrade(&abs);
    }
    Ok(out)
}

#[cfg(feature = "library")]
fn library_index_command(
    folder: &Option<PathBuf>,
    root: &Option<PathBuf>,
    allow: &[PathBuf],
    max_files: usize,
    max_mib: u64,
    rehash: bool,
    no_embed: bool,
) -> Result<Value> {
    let target_root = folder
        .as_deref()
        .or(root.as_deref())
        .ok_or_else(|| anyhow::anyhow!("pass a folder or `--root <FOLDER>`"))?;
    crate::find::corpora_index_with(
        &crate::state::state_dir()?,
        target_root,
        allow,
        max_files,
        max_mib,
        rehash,
        no_embed,
    )
}
/// Commands that open the database for writing (and migrate it).
fn writes(a: &Action) -> bool {
    match a {
        #[cfg(feature = "library")]
        Action::Index { .. } => true,
        #[cfg(feature = "memory")]
        Action::Remember { .. }
        | Action::Forget { .. }
        | Action::MemoryRestore { .. }
        | Action::MemoryTag { .. }
        | Action::MemoryRescope { .. } => true,
        Action::Propose { .. } | Action::Validate { .. } | Action::RebuildEmbeddings { .. } => true,
        _ => false,
    }
}
#[cfg(feature = "code")]
pub(crate) fn canonical(root: &Path) -> Result<PathBuf> {
    std::path::absolute(root).map_err(|e| anyhow::anyhow!("project folder {}: {e}", root.display()))
}

#[cfg(feature = "code")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodeView {
    Full,
    Body,
    Targeted,
}

/// A symbol lookup, with optional source lines and related Memory and Library context.
#[cfg(feature = "code")]
pub(crate) fn code_lookup(root: &Path, name: &str, limit: usize, view: CodeView) -> Result<Value> {
    let db = code_db_fresh(root)?;
    let mut v = if view == CodeView::Targeted {
        footnote_code::lookup_targeted(&db, name, limit)?
    } else {
        footnote_code::lookup(&db, name, limit)?
    };
    if view != CodeView::Full {
        let stale = v["stale"].clone();
        let max = if view == CodeView::Targeted { 6 } else { 150 };
        let field = if view == CodeView::Targeted {
            "preview"
        } else {
            "body"
        };
        if let Some(list) = v["symbols"].as_array_mut() {
            for s in list {
                let (Some(path), Some(a), Some(b)) = (
                    s["path"].as_str(),
                    s["lines"][0].as_u64(),
                    s["lines"][1].as_u64(),
                ) else {
                    continue;
                };
                if a == 0
                    || b < a
                    || (view == CodeView::Targeted
                        && stale
                            .as_array()
                            .is_some_and(|files| files.contains(&s["path"])))
                {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(root.join(path)) {
                    let mut lines = text.lines().skip(a as usize - 1).take((b - a + 1) as usize);
                    let source = lines.by_ref().take(max).collect::<Vec<_>>().join("\n");
                    s[field] = if view == CodeView::Targeted {
                        json!(source.chars().take(480).collect::<String>())
                    } else {
                        json!(source)
                    };
                    if view == CodeView::Body && lines.next().is_some() {
                        s["body_cut_at"] = json!(max);
                    }
                }
            }
        }
    }
    if view == CodeView::Targeted {
        v["expand"] = json!(
            "Read path:lines (1-based, inclusive). Repeat without targeted for full links and related context. Re-index stale files first."
        );
        return Ok(v);
    }
    if v["symbols"].as_array().is_some_and(|s| !s.is_empty()) {
        let files: Vec<String> = v["symbols"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["path"].as_str().map(String::from))
            .collect();
        v["related"] = crate::find::related(name, &files, 3);
    }
    Ok(v)
}

/// The impact radius plus the memories anchored to the files it reaches ("last time this broke...").
#[cfg(feature = "code")]
pub(crate) fn code_impact(root: &Path, name: &str, depth: usize, limit: usize) -> Result<Value> {
    let db = code_db_fresh(root)?;
    let mut v = footnote_code::impact(&db, name, depth, limit)?;
    // The same per-definition summary and radius the PreToolUse hook shows before an edit (#417).
    v["radius"] = footnote_code::symbol_impacts(&db, Some(root), name)?
        .iter()
        .map(footnote_code::SymbolImpact::to_json)
        .collect();
    let files: Vec<String> = v["found"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["path"].as_str().map(String::from))
        .chain(
            v["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| f.as_str().map(String::from)),
        )
        .collect();
    v["memories"] = crate::find::related_memories(name, &files, 5);
    Ok(v)
}

/// Blast radius of a `git diff` plus deterministically anchored `locked` decisions and `fix` memories (#85).
#[cfg(feature = "code")]
pub(crate) fn code_impact_diff(
    root: &Path,
    base: Option<&str>,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let abs = canonical(root)?;
    let mut v = footnote_code::impact_diff(&code_db_fresh(&abs)?, &abs, base, depth, limit)?;
    let mut anchors: Vec<String> = Vec::new();
    for f in v["changed_files"].as_array().into_iter().flatten() {
        if let Some(p) = f["path"].as_str() {
            anchors.push(p.to_string());
        }
    }
    for s in v["changed_symbols"].as_array().into_iter().flatten() {
        if let Some(n) = s["name"].as_str() {
            anchors.push(n.to_string());
        }
    }
    for u in v["untracked_files"].as_array().into_iter().flatten() {
        if let Some(p) = u.as_str() {
            anchors.push(p.to_string());
        }
    }
    anchors.sort();
    anchors.dedup();

    let (locked_decisions, fixes, memories) = diff_anchored_memories(&abs, &anchors, limit);
    if let Some(counts) = v["counts"].as_object_mut() {
        counts.insert("locked_decisions".into(), json!(locked_decisions.len()));
        counts.insert("fixes".into(), json!(fixes.len()));
        counts.insert("memories".into(), json!(memories.len()));
    }
    v["locked_decisions"] = json!(locked_decisions);
    v["fixes"] = json!(fixes);
    v["memories"] = json!(memories);
    Ok(v)
}

/// Query read-only anchored memories for touched diff files/symbols, scoped to `global` + current project
/// and strictly excluding `personal` records (#85).
#[cfg(all(feature = "code", feature = "memory"))]
fn diff_anchored_memories(
    abs_root: &Path,
    anchors: &[String],
    limit: usize,
) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    if anchors.is_empty() || limit == 0 {
        return (vec![], vec![], vec![]);
    }
    let Ok(state) = crate::state::state_dir() else {
        return (vec![], vec![], vec![]);
    };
    let enabled = footnote_core::config::product_settings(&state, "memory")
        .map_or(true, |s| s["enabled"].as_bool().unwrap_or(true));
    if !enabled {
        return (vec![], vec![], vec![]);
    }
    let Some(db) = crate::status::memory_db(&state).ok().filter(|p| p.exists()) else {
        return (vec![], vec![], vec![]);
    };
    let project =
        crate::memory::normalize_scope(&crate::hook::project_of(&abs_root.to_string_lossy()));
    if project.is_empty() || project == "personal" {
        return (vec![], vec![], vec![]);
    }
    let Ok(conn) = open(&db, false) else {
        return (vec![], vec![], vec![]);
    };
    let fetch_limit = (limit.max(1) * 4).clamp(50, 200);
    let mut hits = crate::memory::anchored_in_scope(&conn, anchors, Some(&project), fetch_limit)
        .unwrap_or_default();
    // Defense in depth: never leak personal or foreign-project memories.
    hits.retain(|m| {
        let scope = m["scope"]
            .as_str()
            .map(crate::memory::normalize_scope)
            .unwrap_or_default();
        scope != "personal" && (scope == "global" || scope == project)
    });

    let has_tag = |m: &Value, tag: &str| {
        m["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some(tag)))
    };
    let compact = |m: &Value| {
        let text: String = m["text"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect();
        json!({
            "id": m["id"],
            "kind": m["kind"],
            "scope": m["scope"],
            "observed_at": m["observed_at"],
            "tags": m["tags"],
            "text": text,
        })
    };
    let recency_cmp = |a: &Value, b: &Value| {
        b["observed_at"]
            .as_str()
            .unwrap_or_default()
            .cmp(a["observed_at"].as_str().unwrap_or_default())
            .then_with(|| {
                b["id"]
                    .as_i64()
                    .unwrap_or(0)
                    .cmp(&a["id"].as_i64().unwrap_or(0))
            })
    };

    let mem_cap = limit.min(20);
    let mut locked_raw: Vec<&Value> = hits.iter().filter(|m| has_tag(m, "locked")).collect();
    locked_raw.sort_by(|a, b| recency_cmp(a, b));
    let locked_decisions: Vec<Value> = locked_raw.into_iter().take(mem_cap).map(compact).collect();

    let mut fixes_raw: Vec<&Value> = hits
        .iter()
        .filter(|m| m["kind"].as_str() == Some("fix"))
        .collect();
    fixes_raw.sort_by(|a, b| recency_cmp(a, b));
    let fixes: Vec<Value> = fixes_raw.into_iter().take(mem_cap).map(compact).collect();

    let mut all_raw: Vec<&Value> = hits.iter().collect();
    all_raw.sort_by(|a, b| {
        let rank = |m: &Value| -> u8 {
            if has_tag(m, "locked") {
                0
            } else if m["kind"].as_str() == Some("fix") {
                1
            } else {
                2
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| recency_cmp(a, b))
    });
    let memories: Vec<Value> = all_raw.into_iter().take(mem_cap).map(compact).collect();

    (locked_decisions, fixes, memories)
}

#[cfg(all(feature = "code", not(feature = "memory")))]
fn diff_anchored_memories(
    _abs_root: &Path,
    _anchors: &[String],
    _limit: usize,
) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    (vec![], vec![], vec![])
}

/// One graph per project, in `state` (never inside the repository), named after the project's canonical path.
#[cfg(feature = "code")]
pub(crate) fn code_db_in(state: &Path, root: &Path) -> Result<PathBuf> {
    let key = footnote_core::hash(canonical(root)?.to_string_lossy().as_bytes());
    Ok(state.join("code").join(format!("{}.db", &key[..16])))
}

/// One graph per project, in the state folder (never inside the repository), named after the project's canonical path.
#[cfg(feature = "code")]
pub(crate) fn code_db(root: &Path) -> Result<PathBuf> {
    code_db_in(&crate::state::state_dir()?, root)
}

/// Files that may change before a query syncs inside it; more go to a background `code-sync` (#416).
#[cfg(feature = "code")]
const CODE_SYNC_INLINE: usize = 32;

/// The project's graph, brought up to date before a query when it is out of date (#416): a few changed files are synced
/// now, a larger change or a graph from before change tracking goes to a background `code-sync`, and a running sync is
/// waited for up to two seconds. Never costs the answer: whatever is still out of date, the answer says so (#415).
#[cfg(feature = "code")]
pub(crate) fn code_db_fresh(root: &Path) -> Result<PathBuf> {
    let db = code_db(root)?;
    if footnote_code::sync::autosync_enabled() && db.is_file() {
        let abs = canonical(root)?;
        crate::code_pool::global_pool().evict(&db);
        if let Ok(footnote_code::Reconciled::Background) = footnote_code::reconcile(
            &abs,
            &db,
            CODE_SYNC_INLINE,
            std::time::Duration::from_secs(2),
        ) {
            let _ = spawn_code_sync(&abs);
        }
    }
    Ok(db)
}

/// Start a detached background Footnote command for `root` (inheritable pipes closed on Windows).
#[cfg(feature = "code")]
fn spawn_background_for_root(args: &[&str], root: &Path) -> Result<()> {
    if cfg!(test) {
        return Ok(()); // the test harness is not the footnote binary
    }
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(args).arg(root);
    #[cfg(feature = "memory")]
    crate::hook::spawn_background(&mut cmd)?;
    #[cfg(not(feature = "memory"))]
    {
        use std::process::Stdio;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // Reaped when it ends, so a long-lived MCP server keeps no zombies.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    Ok(())
}

/// Start `footnote code-sync --queued` for `root` in the background, detached from the caller (hooks, queries).
#[cfg(feature = "code")]
pub(crate) fn spawn_code_sync(root: &Path) -> Result<()> {
    spawn_background_for_root(&["code-sync", "--queued", "--root"], root)
}

/// Start `footnote code-index --precise-upgrade` for `root` in the background after fast parser indexing.
#[cfg(feature = "code")]
pub(crate) fn spawn_precise_upgrade(root: &Path) -> Result<()> {
    spawn_background_for_root(&["code-index", "--precise-upgrade"], root)
}

#[cfg(feature = "code")]
#[allow(clippy::too_many_arguments)]
fn code_refactor(
    rename: Option<&str>,
    move_from: Option<&str>,
    dissolve: Option<&str>,
    to: Option<&str>,
    plan_path: Option<&Path>,
    out_path: Option<&Path>,
    root_opt: Option<&Path>,
    apply: bool,
) -> Result<Value> {
    use anyhow::Context as _;
    use footnote_code::{RefactorKind, RefactorPlan, apply_plan, plan_refactor};
    use std::io::Read as _;

    let (abs_root, plan) = if let Some(p) = plan_path {
        let raw = if p == Path::new("-") {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .context("failed to read JSON refactor plan from stdin")?;
            s
        } else {
            footnote_core::no_links(p)
                .with_context(|| format!("refusing symlink/reparse point `{}`", p.display()))?;
            std::fs::read_to_string(p)
                .with_context(|| format!("failed to read refactor plan `{}`", p.display()))?
        };
        let parsed_val: Value =
            serde_json::from_str(&raw).context("refactor plan must be valid JSON")?;
        let plan = RefactorPlan::from_json(&parsed_val)?;
        let root_ref = match root_opt {
            Some(r) => r,
            None if !plan.root.is_empty() => Path::new(&plan.root),
            None => Path::new("."),
        };
        (canonical(root_ref)?, plan)
    } else {
        let (kind, target) = match (rename, move_from, dissolve) {
            (Some(sym), None, None) => (RefactorKind::Rename, sym),
            (None, Some(src), None) => (RefactorKind::Move, src),
            (None, None, Some(src)) => (RefactorKind::Dissolve, src),
            _ => bail!("specify one of --rename, --move, --dissolve, or --plan"),
        };
        let to = to.ok_or_else(|| {
            anyhow::anyhow!("`--to` is required with --rename, --move, or --dissolve")
        })?;
        let abs_root = canonical(root_opt.unwrap_or_else(|| Path::new(".")))?;
        let db = code_db(&abs_root).ok().filter(|p| p.is_file());
        let plan = plan_refactor(db.as_deref(), &abs_root, kind, target, to)?;
        (abs_root, plan)
    };

    if let Some(out) = out_path {
        let check_output = || {
            footnote_core::no_links(out)
                .with_context(|| format!("refusing symlink/reparse point `{}`", out.display()))
        };
        check_output()?;
        if let Some(parent) = out.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
            check_output()?;
        }
        let body = serde_json::to_string_pretty(&plan.to_json())?;
        std::fs::write(out, body)
            .with_context(|| format!("failed to write refactor plan `{}`", out.display()))?;
    }

    if apply {
        let db = code_db(&abs_root).ok().filter(|p| p.is_file());
        let report = apply_plan(&abs_root, db.as_deref(), &plan)?;
        return Ok(report.to_json());
    }
    Ok(plan.to_json())
}

/// Step name of a command in the metrics file.
fn action_name(a: &Action) -> &'static str {
    match a {
        #[cfg(all(feature = "encryption", windows))]
        Action::Personal { .. } => "personal",
        #[cfg(feature = "library")]
        Action::Index { .. } => "index",
        Action::RebuildEmbeddings { .. } => "rebuild-embeddings",
        Action::Search { mode, .. } => match mode.as_deref() {
            Some("hybrid") => "search-hybrid",
            Some(_) => "search-lexical",
            None => "search",
        },
        Action::Get { .. } => "get",
        Action::Propose { .. } => "propose",
        Action::Validate { .. } => "validate",
        Action::GetRecord { .. } => "get-record",
        Action::Backup { .. } => "backup",
        Action::Stats => "stats",
        #[cfg(feature = "memory")]
        Action::Remember { .. } => "remember",
        #[cfg(feature = "memory")]
        Action::Forget { .. } => "forget",
        #[cfg(feature = "memory")]
        Action::MemoryRestore { .. } => "memory-restore",
        #[cfg(feature = "memory")]
        Action::MemoryReview { .. } => "memory-review",
        #[cfg(feature = "memory")]
        Action::MemoryClean { .. } => "memory-clean",
        #[cfg(feature = "memory")]
        Action::Memory { .. } => "memory",
        #[cfg(feature = "memory")]
        Action::MemoryTag { .. } => "memory-tag",
        #[cfg(feature = "memory")]
        Action::MemoryRescope { .. } => "memory-rescope",
        #[cfg(feature = "memory")]
        Action::MemoryPack { .. } => "memory-pack",
        #[cfg(feature = "memory")]
        Action::MemoryRecall { .. } => "memory-recall",
        Action::Serve { .. } => "serve",
        Action::Mcp => "mcp",
        Action::Install { .. } => "install",
        Action::Hook { .. } => "hook",
        #[cfg(feature = "library")]
        Action::PdfExtract { .. } => "pdf-extract",
        Action::Audit { .. } => "audit",
        Action::Run { .. } => "run",
        Action::Output { .. } => "output",
        #[cfg(feature = "code")]
        Action::CodeIndex { .. } => "code-index",
        #[cfg(feature = "code")]
        Action::CodeSync { .. } => "code-sync",
        #[cfg(feature = "code")]
        Action::Code { .. } => "code",
        #[cfg(feature = "code")]
        Action::CodeImpact { .. } => "code-impact",
        #[cfg(feature = "code")]
        Action::CodeRefactor { .. } => "code-refactor",
        #[cfg(feature = "code")]
        Action::CodeUnresolved { .. } => "code-unresolved",
        #[cfg(feature = "code")]
        Action::Stack { .. } => "stack",
        #[cfg(feature = "code")]
        Action::Frame { .. } => "frame",
        #[cfg(feature = "code")]
        Action::CodeMap { .. } => "code-map",
        #[cfg(feature = "code")]
        Action::CodeIo { .. } => "code-io",
        Action::Options => "options",
        Action::Status => "status",
        #[cfg(feature = "library")]
        Action::Crawl { .. } => "crawl",
        Action::Jobs { .. } => "jobs",
        #[cfg(feature = "memory")]
        Action::Projects { .. } => "projects",
        #[cfg(feature = "memory")]
        Action::AgentAsk { .. } => "agent-ask",
        #[cfg(feature = "memory")]
        Action::AgentCommit { .. } => "agent-commit",
        #[cfg(feature = "memory")]
        Action::Activity { .. } => "activity",
        Action::Usage { .. } => "usage",
        Action::Gain { .. } => "gain",
        Action::Find { .. } => "find",
        Action::Pack { .. } => "pack",
        Action::Corpora { .. } => "corpora",
        #[cfg(feature = "library")]
        Action::Docs { .. } => "docs",
        #[cfg(feature = "library")]
        Action::Skills { .. } => "skills",
        #[cfg(feature = "memory")]
        Action::MemoryList { .. } => "memory-list",
        Action::Models { .. } => "models",
        Action::Uninstall { .. } => "uninstall",
        Action::Config { .. } => "config",
        Action::Gpu { .. } => "gpu",
        Action::Plugins { .. } => "plugins",
        Action::Update { .. } => "update",
        Action::Rollback => "rollback",
        Action::Embed { .. } => "embed",
        Action::Metrics { .. } => "metrics",
        Action::Grep { .. } => "grep",
        Action::AuditPrefix { .. } => "audit-prefix",
    }
}
/// Models for a search; empty means lexical. Hybrid is the default whenever the corpus has vectors from installed models
/// (it scored higher on every documentation and memory benchmark), so agents need not know model paths.
pub fn search_models(
    c: &rusqlite::Connection,
    mode: Option<&str>,
    model: Vec<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let installed = || -> Vec<PathBuf> {
        // A memory database is searched with the models Memory is configured with (`footnote models use`, as the hook does),
        // not with every installed model that once gave it vectors: in the daemon each one stays in RAM (#517).
        #[cfg(feature = "memory")]
        if footnote_search::store::is_memory_db(c).unwrap_or(false) {
            let configured = crate::state::state_dir()
                .and_then(|s| crate::models::in_use(&s))
                .unwrap_or_default();
            return crate::semantic::embedded_with(
                c,
                configured
                    .into_iter()
                    .map(PathBuf::from)
                    .filter(|p| p.join("manifest.json").is_file()),
            );
        }
        let dir = crate::state::state_dir().map(|s| crate::models::models_dir(&s));
        let mut dirs: Vec<PathBuf> = dir
            .ok()
            .and_then(|d| std::fs::read_dir(d).ok())
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("manifest.json").is_file())
            .collect();
        dirs.sort();
        crate::semantic::embedded_with(c, dirs)
    };
    match (mode, model.is_empty()) {
        (Some("lexical"), false) => bail!("--model requires --mode hybrid"),
        (Some("lexical"), true) => Ok(vec![]),
        (Some("hybrid"), true) => {
            let found = installed();
            if found.is_empty() {
                bail!(
                    "hybrid needs this corpus's embedding models: pass --model, or install them with `footnote models install`"
                );
            }
            Ok(found)
        }
        (_, false) => Ok(model),
        (_, true) => Ok(installed()),
    }
}

/// Hook stdout belongs to the agent's event protocol. Failures must never block a session.
fn run_hook(step: Option<&HookStep>) {
    if matches!(step, Some(HookStep::Lean)) {
        crate::run::run_lean_hook();
    } else {
        #[cfg(feature = "memory")]
        crate::hook::run(matches!(step, Some(HookStep::Embed)));
    }
}

/// `footnote hook`, `hook lean` and `hook embed` are the most frequent calls (every agent event), so they skip building
/// the clap tree of ~60 subcommands (#247). Exactly these three argument lists match; anything else (extra arguments,
/// `--help`, `--version`, a global flag) returns `None` and goes through clap as before. The outer `Option` is the match,
/// the inner one is the optional sub-step, as in `Action::Hook`.
fn hook_fast_path<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Option<Option<HookStep>> {
    match args {
        [] => Some(None),
        [step] => match step.as_ref().to_str()? {
            "lean" => Some(Some(HookStep::Lean)),
            #[cfg(feature = "memory")]
            "embed" => Some(Some(HookStep::Embed)),
            _ => None,
        },
        _ => None,
    }
}

pub fn run() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some((first, rest)) = args.split_first()
        && first == "hook"
        && let Some(step) = hook_fast_path(rest)
    {
        run_hook(step.as_ref());
        return;
    }
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e)
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            print!("{e}");
            return;
        }
        Err(e) => {
            println!("{}", json!({"error":e.to_string()}));
            std::process::exit(2);
        }
    };
    #[cfg(all(feature = "encryption", windows))]
    if let Action::Personal { action } = &cli.command {
        if let Err(e) = crate::personal::run(action) {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
        return;
    }
    if let Action::Hook { step } = &cli.command {
        run_hook(step.as_ref());
        return;
    }
    #[cfg(feature = "library")]
    {
        // Library PDFs always parse in a fresh child of this binary, never in this process (#495).
        if let Ok(exe) = std::env::current_exe() {
            footnote_library::extract::register_self_pdf_extractor(exe);
        }
        if let Action::PdfExtract { path } = &cli.command {
            use std::io::Write;
            let bytes = footnote_library::extract::pdf_child_envelope(path);
            let _ = std::io::stdout().write_all(&bytes);
            return;
        }
    }
    // `footnote run` emits the filtered/raw command output directly and preserves the exact child exit code.
    if let Action::Run {
        raw,
        no_store,
        stdin,
        rewrite,
        family,
        no_footer,
        raw_stderr,
        command,
    } = &cli.command
    {
        let code = crate::run::run_cli(&crate::run::RunOptions {
            raw: *raw,
            no_store: *no_store,
            stdin_mode: *stdin,
            rewrite: rewrite.clone(),
            family_override: family
                .as_deref()
                .and_then(crate::run::CommandFamily::parse_override),
            no_footer: *no_footer,
            raw_stderr: *raw_stderr,
            command: command.clone(),
        });
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
    // In MCP mode stdout belongs to the JSON-RPC transport: a serve-level
    // failure is reported on stderr instead of the CLI's JSON envelope.
    let serving = matches!(cli.command, Action::Serve { .. } | Action::Mcp);
    let raw_stdout = serving
        || matches!(cli.command, Action::Grep { json: false, .. })
        || matches!(&cli.command, Action::Pack { format, .. } if format == "markdown");
    // No response cap for bulk output by design (`embed`), nor for the inventories the launcher shows whole: a Library
    // with thousands of stale corpora must still list them, so they can be cleared (#122). `corpora prune` cuts its own
    // list of paths.
    let uncapped = matches!(
        cli.command,
        Action::Embed { .. } | Action::Status | Action::Corpora { .. }
    );
    crate::metrics::started!(format!("cli.{}", action_name(&cli.command)));
    match crate::metrics::timed!(format!("cli.{}", action_name(&cli.command)), execute(cli)) {
        Ok(v) => {
            if raw_stdout {
                return;
            }
            let encoded = v.to_string();
            if encoded.len() > 256_000 && !uncapped {
                println!(
                    "{}",
                    json!({"error":"response exceeds 256k byte limit; narrow search"})
                );
                std::process::exit(1);
            }
            println!("{encoded}");
        }
        Err(e) => {
            if serving {
                eprintln!("{}", json!({"error":e.to_string()}));
                std::process::exit(1);
            }
            println!("{}", json!({"error":e.to_string()}));
            std::process::exit(1);
        }
    }
}

#[cfg(all(test, feature = "encryption", windows))]
mod crash_report_tests {
    #[test]
    fn opening_an_encrypted_store_keeps_the_heap_out_of_crash_reports() {
        use windows_sys::Win32::System::ErrorReporting::{
            WER_FAULT_REPORTING_FLAG_NOHEAP, WerGetFlags,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        super::keep_heap_out_of_crash_reports();
        let mut flags = 0;
        // SAFETY: reads this process's own WER flags into a local.
        let hr = unsafe { WerGetFlags(GetCurrentProcess(), &mut flags) };
        assert_eq!(hr, 0);
        assert_ne!(flags & WER_FAULT_REPORTING_FLAG_NOHEAP, 0);
    }
}

#[cfg(test)]
mod hook_fast_path_tests {
    use super::*;

    #[test]
    fn matches_exactly_the_hook_forms() {
        let none: [&str; 0] = [];
        assert!(matches!(hook_fast_path(&none), Some(None)));
        assert!(matches!(
            hook_fast_path(&["lean"]),
            Some(Some(HookStep::Lean))
        ));
        #[cfg(feature = "memory")]
        assert!(matches!(
            hook_fast_path(&["embed"]),
            Some(Some(HookStep::Embed))
        ));
    }

    #[test]
    fn leaves_everything_else_to_clap() {
        for args in [
            &["--help"][..],
            &["-h"],
            &["--version"],
            &["-V"],
            &["lean", "extra"],
            &["lean", "--help"],
            &["Lean"],
            &["bogus"],
            &[""],
            &["--lean"],
        ] {
            assert!(hook_fast_path(args).is_none(), "{args:?}");
        }
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    /// Flags as letters: m memory, l lean, r remove-rtk, p add-to-path, d `--db` given.
    fn plan(flags: &str) -> InstallPlan {
        install_plan(InstallFlags {
            memory: flags.contains('m'),
            lean: flags.contains('l'),
            remove_rtk: flags.contains('r'),
            add_to_path: flags.contains('p'),
            has_db: flags.contains('d'),
        })
    }

    #[test]
    fn install_without_flags_registers_memory_and_lean() {
        assert_eq!(plan(""), InstallPlan::MemoryAndLean);
        // `--add-to-path` with no target flag is only the PATH entry.
        assert_eq!(plan("p"), InstallPlan::PathOnly);
    }

    #[test]
    fn install_single_flags_pick_one_step() {
        assert_eq!(plan("m"), InstallPlan::Memory);
        assert_eq!(plan("l"), InstallPlan::Lean);
        assert_eq!(plan("r"), InstallPlan::RemoveRtk);
        assert_eq!(plan("d"), InstallPlan::Database);
    }

    #[test]
    fn install_flag_pairs() {
        assert_eq!(plan("ml"), InstallPlan::MemoryAndLean);
        assert_eq!(plan("mlr"), InstallPlan::MemoryAndLean);
        // `--remove-rtk` with `--memory` is the memory step; the rtk removal is not run.
        assert_eq!(plan("mr"), InstallPlan::Memory);
        // Lean wins over `--remove-rtk`, which it applies itself.
        assert_eq!(plan("lr"), InstallPlan::Lean);
    }

    #[test]
    fn install_db_picks_the_corpus_unless_a_flag_narrows_it() {
        assert_eq!(plan("pd"), InstallPlan::Database);
        assert_eq!(plan("md"), InstallPlan::Memory);
        assert_eq!(plan("ld"), InstallPlan::Lean);
        assert_eq!(plan("rd"), InstallPlan::RemoveRtk);
        assert_eq!(plan("mld"), InstallPlan::MemoryAndLean);
    }

    #[test]
    fn install_add_to_path_only_stands_alone_without_other_flags() {
        for others in ["m", "l", "r", "d"] {
            assert_ne!(plan(&format!("{others}p")), InstallPlan::PathOnly);
        }
    }

    /// Parsing the full `Cli` needs the 8 MB stack the command thread gets (#265); a test thread has 2 MB.
    fn needs(args: &[&str]) -> bool {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, || {
                    let cli = Cli::try_parse_from(
                        std::iter::once("footnote").chain(args.iter().copied()),
                    )
                    .expect("valid arguments");
                    needs_db(&cli.command, cli.db.is_some())
                })
                .unwrap()
                .join()
                .unwrap()
        })
    }

    #[test]
    fn database_free_commands_skip_the_database() {
        for args in [
            &["status"][..],
            &["install"],
            &["usage"],
            &["config", "get"],
            &["options"],
        ] {
            assert!(!needs(args), "{args:?}");
        }
    }

    #[test]
    fn database_commands_open_it() {
        for args in [
            &["--db", "x.db", "stats"][..],
            &["--db", "x.db", "search", "q"],
            &["--db", "x.db", "get", "1"],
        ] {
            assert!(needs(args), "{args:?}");
        }
    }

    #[cfg(feature = "library")]
    #[test]
    fn index_opens_the_database_only_when_one_is_given() {
        assert!(!needs(&["index", "docs"]));
        assert!(needs(&["--db", "x.db", "index", "docs"]));
    }
}
