//! Subcommand enums referenced by `Action` variants.
use clap::Subcommand;
use std::path::PathBuf;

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
    /// Download models: pinned revisions, checked hashes. A GGUF model first needs the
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
    /// Shrink cached docs databases (schema v5 to v6, then `VACUUM`). Without `--apply`, only report.
    Compact {
        /// Migrate and vacuum the databases.
        #[arg(long)]
        apply: bool,
        /// Also mark crawled pages folders NTFS-compressed (Windows only; needs `--apply`).
        #[arg(long)]
        ntfs_compress: bool,
        /// The report is always JSON.
        #[arg(long)]
        json: bool,
    },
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
    /// Remove an installed plugin and its install record, or an added GGUF runtime provider.
    Remove { name: String },
    /// Add a signed GGUF runtime provider (ABI v3) from a local folder, without activating it.
    AddProvider {
        /// Folder with `plugins-manifest.json`, the runtime's files and their `.sig` files.
        from: PathBuf,
        /// Trust this Ed25519 publisher key (64 hex) for the package, instead of the Footnote release keys.
        #[arg(long)]
        publisher_key: Option<String>,
        /// Consent to adding native code that runs once selected.
        #[arg(long)]
        yes: bool,
    },
    /// Make an added GGUF runtime provider the active one, after its signatures and ABI pass.
    Select { id: String },
    /// Go back to the default GGUF runtime (llama.cpp).
    Reset,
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
    /// Download and verify the Vulkan GPU add-on from the matching GitLab release (or its GitHub mirror), then turn GPU embedding on.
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
