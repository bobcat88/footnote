//! The `footnote` command line: the clap definitions of every command and `run`, which dispatches each one to its module
//! and prints its JSON result. Most modules are reached from here, so it is the place to start reading. Hook and `run`
//! output belong to the agent's protocol and skip the JSON wrapper.
pub use crate::cli::AuditAction;
use crate::cli::{
    Action, Cli, ConfigAction, CorporaAction, GpuAction, HookStep, JobsAction, ModelsAction,
    PluginsAction,
};
#[cfg(feature = "code")]
use crate::cli::{CodeIndexOfferAction, StackWrite};
#[cfg(feature = "library")]
use crate::cli::{DocsAction, SkillsAction};
#[cfg(feature = "memory")]
use crate::cli::{ExperimentAction, MemoryAction, ProjectsAction};
use crate::cli::{ProseLintAction, ProsePackAction};
use anyhow::{Result, bail};
use clap::Parser;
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
        .and_then(|state| footnote_core::config::product_settings_arc(&state, "memory"))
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
    let fallback_days = crate::state::state_dir()
        .map(|state| footnote_core::config::compact_fallback_days(&state))
        .unwrap_or(footnote_core::config::DEFAULT_COMPACT_FALLBACK_DAYS);
    let now = time::OffsetDateTime::now_utc();
    let today = now.date();
    let hours = i64::try_from(ttl.handoff_hours).unwrap_or(i64::MAX / 3600);
    let since = (now - time::Duration::hours(hours)).date();
    crate::memory::context_pack_with_fallback_days(
        c,
        project,
        max_chars,
        limit,
        &since.to_string(),
        &today.to_string(),
        mode,
        fallback_days,
    )
}

/// The personal store a database belongs to: a `memory.db` inside a folder that `footnote personal init` completed (its `ready`
/// marker and key id beside it). Every command opens through `open`, so the hook, MCP, daemon, status, review and find all read
/// an encrypted store the same way, with the key from the operating system's store (#128).
pub(crate) fn personal_dir(path: &Path) -> Option<&Path> {
    let dir = path.parent()?;
    (is_memory_db_name(path) && dir.join("ready").is_file() && dir.join("key.id").is_file())
        .then_some(dir)
}

/// A process that opens an encrypted store holds decrypted memory in its heap: Windows Error Reporting must leave the heap out of
/// any crash report it writes for this process (#173). Set once, for the life of the process; other processes are not affected.
/// A refusal by Windows is warned about once and returned to every caller, who decides whether to go on.
#[cfg(all(feature = "encryption", windows))]
pub(crate) fn keep_heap_out_of_crash_reports() -> Result<()> {
    static HRESULT: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    wer_flag_result(*HRESULT.get_or_init(|| {
        use windows_sys::Win32::System::ErrorReporting::{
            WER_FAULT_REPORTING_FLAG_NOHEAP, WerSetFlags,
        };
        // SAFETY: plain Win32 call with a constant flag; it affects only this process's future crash reports.
        let hr = unsafe { WerSetFlags(WER_FAULT_REPORTING_FLAG_NOHEAP) };
        if let Err(e) = wer_flag_result(hr) {
            eprintln!("footnote: warning: {e}");
        }
        hr
    }))
}

/// `WerSetFlags` succeeded only on `S_OK`.
#[cfg(all(feature = "encryption", windows))]
fn wer_flag_result(hr: i32) -> Result<()> {
    if hr != 0 {
        bail!(
            "WerSetFlags failed (HRESULT 0x{hr:08X}): a Windows crash report could include decrypted memory"
        );
    }
    Ok(())
}

#[path = "reader_pool.rs"]
pub(crate) mod reader_pool;

#[path = "search_batch.rs"]
pub(crate) mod search_batch;

/// Open a database: an encrypted personal store through its key, anything else as before.
pub fn open(path: &Path, write: bool) -> Result<rusqlite::Connection> {
    if write {
        reader_pool::evict(path);
    }
    if let Some(dir) = personal_dir(path) {
        #[cfg(all(feature = "encryption", windows))]
        {
            // Warned about inside; an ordinary open goes on, `footnote personal` refuses.
            let _ = keep_heap_out_of_crash_reports();
            return footnote_memory::personal_store::open_existing(dir, write);
        }
        #[cfg(not(all(feature = "encryption", windows)))]
        bail!(
            "{} is an encrypted personal store; this build of Footnote cannot open it (needs the encryption feature, Windows for now)",
            dir.display()
        );
    }
    refuse_plain_open_of_marked_store(path)?;
    footnote_search::store::open(path, write)
}

const PERSONAL_READY: &[u8] = b"footnote-personal-v1\n";

/// `footnote personal use` records the store's database in `memory.encrypted_store`. Refuse a plain open for that path or for a
/// `memory.db` beside a surviving store marker (`key.id`, or `ready` holding the store marker bytes) so plaintext is not created
/// there (#1135, #1176). Unmarked paths and unrelated `ready` files are untouched.
fn refuse_plain_open_of_marked_store(path: &Path) -> Result<()> {
    let here = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let marked = match crate::state::state_dir() {
        Ok(state) => match footnote_core::config::product_settings_arc(&state, "memory") {
            Ok(s) => s["encrypted_store"].as_str().map(PathBuf::from),
            Err(err) => {
                if is_memory_db_name(&here)
                    && !matches!(
                        std::fs::symlink_metadata(state.join("memory.json")),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound
                    )
                {
                    bail!(
                        "{}: cannot read memory settings to verify whether it is an encrypted personal store ({err:#}); refusing to open it as a plaintext database",
                        here.display()
                    );
                }
                None
            }
        },
        Err(_) => None,
    };
    let same_as_marked = marked.is_some_and(|marked| same_store_path(&here, &marked));
    if same_as_marked {
        let ready_missing = here
            .parent()
            .is_some_and(|dir| !dir.join("ready").is_file());
        if ready_missing && here.symlink_metadata().is_ok() {
            bail!(
                "{} is configured as an encrypted personal store and its `ready` marker is missing, but `memory.db` is still present; refusing to open or overwrite it. Inspect, back up, or remove it manually before restoring from a backup, or run `footnote personal stop-using` to go back to the plain database",
                here.display()
            );
        }
        bail!(
            "{} is configured as an encrypted personal store but its store files are missing; refusing to create a plaintext database there. Restore it from a backup with `footnote personal restore`, or run `footnote personal stop-using` to go back to the plain database",
            here.display()
        );
    }
    if is_memory_db_name(&here)
        && let Some(dir) = here.parent()
        && (dir.join("key.id").symlink_metadata().is_ok() || has_personal_ready_marker(dir))
    {
        bail!(
            "{} sits beside encrypted personal-store metadata; refusing to open it as a plaintext database. Restore it from a backup with `footnote personal restore`",
            here.display()
        );
    }
    Ok(())
}

fn same_store_path(a: &Path, b: &Path) -> bool {
    let (a, b) = (
        footnote_core::path_map::normalize_path_key(&a.to_string_lossy()),
        footnote_core::path_map::normalize_path_key(&b.to_string_lossy()),
    );
    if cfg!(windows) {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

fn is_memory_db_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        if cfg!(windows) {
            name.to_string_lossy().eq_ignore_ascii_case("memory.db")
        } else {
            name == "memory.db"
        }
    })
}

fn has_personal_ready_marker(dir: &Path) -> bool {
    let ready = dir.join("ready");
    let Ok(meta) = std::fs::symlink_metadata(&ready) else {
        return false;
    };
    if !meta.is_file() || meta.len() != PERSONAL_READY.len() as u64 {
        return false;
    }
    std::fs::read(&ready).is_ok_and(|bytes| bytes == PERSONAL_READY)
}

/// Scan bounds per `index` run: a mistake such as pointing at a whole disk aborts and rolls back instead of filling the database.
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
/// sends on every start, focus, and Mini poll, none of which writes anything or probes the GPU (`status`, `gain` and
/// `models list` stay on the spawned path). Anything else is refused; there is no pattern to widen.
const WINDOW_READS: &[&[&str]] = &[
    &["status", "--memory"],
    &["jobs"],
    &["projects"],
    &["projects", "--quick"],
    &["activity"],
    &["corpora"],
    &["docs", "list"],
    &["docs", "auto"],
    &["options"],
    &["memory", "health", "--last"],
    &["memory-review"],
    &["config", "get", "launcher.update_check"],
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

/// The command an allowlisted window read stands for, built directly: the hot reads (every start, focus and Mini poll)
/// skip `Cli::try_parse_from`, which builds the clap tree of ~60 subcommands for a fixed argument list (#955). `None`
/// (a read whose feature is not compiled in) falls back to clap, which reports it as before.
fn window_read_action(args: &[&str]) -> Option<Action> {
    Some(match args {
        ["status", "--memory"] => Action::Status { memory: true },
        ["jobs"] => Action::Jobs { action: None },
        #[cfg(feature = "memory")]
        ["projects"] => Action::Projects {
            action: None,
            quick: false,
        },
        #[cfg(feature = "memory")]
        ["projects", "--quick"] => Action::Projects {
            action: None,
            quick: true,
        },
        #[cfg(feature = "memory")]
        ["activity"] => Action::Activity { days: 7 },
        ["corpora"] => Action::Corpora { action: None },
        #[cfg(feature = "library")]
        ["docs", "list"] => Action::Docs {
            action: DocsAction::List,
        },
        #[cfg(all(feature = "library", feature = "code"))]
        ["docs", "auto"] => Action::Docs {
            action: DocsAction::Auto {
                project: None,
                yes: false,
                no: false,
                no_embed: false,
                max_pages: 1000,
                model: Vec::new(),
            },
        },
        ["options"] => Action::Options,
        #[cfg(feature = "memory")]
        ["memory", "health", "--last"] => Action::Memory {
            action: MemoryAction::Health {
                handoff_ttl: None,
                dry_run: false,
                last: true,
            },
        },
        #[cfg(feature = "memory")]
        ["memory-review"] => Action::MemoryReview { limit: 20 },
        ["config", "get", "launcher.update_check"] => Action::Config {
            action: ConfigAction::Get {
                key: Some("launcher.update_check".into()),
            },
        },
        _ => return None,
    })
}

fn run_window_read(args: &[&str]) -> Result<String> {
    let cli = match window_read_action(args) {
        Some(command) => Cli { db: None, command },
        None => Cli::try_parse_from(std::iter::once("footnote").chain(args.iter().copied()))
            .map_err(|e| anyhow::anyhow!(e.to_string()))?,
    };
    let name = action_name(&cli.command);
    let uncapped = matches!(cli.command, Action::Corpora { .. });
    let value = crate::metrics::timed!(format!("cli.{name}"), execute(cli))?;
    let encoded = value.to_string();
    if encoded.len() > 256_000 && !uncapped {
        bail!("response exceeds 256k byte limit; narrow search");
    }
    Ok(encoded)
}

/// Who runs a command. `classify` is the one place that sorts every command; the database requirement and the handler
/// both follow from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    /// Runs on the database `run_with_db` opens.
    Database,
    Lifecycle,
    Machine,
    Report,
    #[cfg(feature = "code")]
    Code,
    #[cfg(feature = "memory")]
    Memory,
    #[cfg(feature = "library")]
    Library,
    /// `run_cli` handles these itself, before the JSON envelope; they never reach `execute`.
    Front,
}

/// The match has no wildcard arm, so a new `Action` fails to compile until it is placed here.
fn classify(command: &Action, has_db: bool) -> Family {
    #[cfg(not(feature = "library"))]
    let _ = has_db;
    match command {
        // `index` without `--db` builds a corpus in the state folder and opens its own database.
        #[cfg(feature = "library")]
        Action::Index { .. } => {
            if has_db {
                Family::Database
            } else {
                Family::Library
            }
        }
        Action::RebuildEmbeddings { .. }
        | Action::Search { batch: None, .. }
        | Action::Get { .. }
        | Action::Propose { .. }
        | Action::Validate { .. }
        | Action::GetRecord { .. }
        | Action::Backup { .. }
        | Action::Stats => Family::Database,
        #[cfg(feature = "memory")]
        Action::Remember { .. }
        | Action::Forget { .. }
        | Action::MemoryRestore { .. }
        | Action::MemoryTag { .. }
        | Action::MemoryRescope { .. }
        | Action::MemoryList { .. }
        | Action::Experiment { .. }
        | Action::MemoryPack { .. }
        | Action::MemoryRecall { .. } => Family::Database,
        Action::Serve { .. }
        | Action::Mcp
        | Action::Install { .. }
        | Action::Update { .. }
        | Action::Rollback
        | Action::Uninstall { .. } => Family::Lifecycle,
        Action::Status { .. }
        | Action::Jobs { .. }
        | Action::Options
        | Action::Models { .. }
        | Action::Config { .. }
        | Action::Gpu { .. }
        | Action::Plugins { .. }
        | Action::Embed { .. }
        | Action::Metrics { .. } => Family::Machine,
        Action::Audit { .. }
        | Action::Output { .. }
        | Action::Usage { .. }
        | Action::Gain { .. }
        | Action::CacheDiagnose { .. }
        | Action::Grep { .. }
        | Action::AuditPrefix { .. }
        | Action::Readiness { .. }
        | Action::Find { .. }
        | Action::Pack { .. }
        | Action::Corpora { .. } => Family::Report,
        #[cfg(feature = "code")]
        Action::CodeIndex { .. }
        | Action::CodeIndexOffer { .. }
        | Action::CodeSync { .. }
        | Action::CodeMap { .. }
        | Action::CodeIo { .. }
        | Action::CodeDead { .. }
        | Action::CodeUnsafe { .. }
        | Action::CodeAudit { .. }
        | Action::CodeBoundaries { .. }
        | Action::Code { .. }
        | Action::CodeUnresolved { .. }
        | Action::Frame { .. }
        | Action::Stack { .. }
        | Action::CodeImpact { .. }
        | Action::Trace { .. }
        | Action::CodeRefactor { .. } => Family::Code,
        #[cfg(feature = "memory")]
        Action::MemoryReview { .. }
        | Action::MemoryClean { .. }
        | Action::Gc { .. }
        | Action::Projects { .. }
        | Action::AgentAsk { .. }
        | Action::AgentCommit { .. }
        | Action::Memory { .. }
        | Action::Activity { .. } => Family::Memory,
        #[cfg(feature = "library")]
        Action::Crawl { .. }
        | Action::Docs { .. }
        | Action::Skills { .. }
        | Action::Fetch { .. } => Family::Library,
        #[cfg(all(feature = "encryption", windows))]
        Action::Personal { .. } => Family::Front,
        #[cfg(feature = "library")]
        Action::PdfExtract { .. } => Family::Front,
        Action::Search { batch: Some(_), .. }
        | Action::ProseLint { .. }
        | Action::Hook { .. }
        | Action::Run { .. } => Family::Front,
    }
}

/// Whether `command` needs the database open before it runs.
#[cfg(test)]
fn needs_db(command: &Action, has_db: bool) -> bool {
    classify(command, has_db) == Family::Database
}

fn execute(cli: Cli) -> Result<Value> {
    match classify(&cli.command, cli.db.is_some()) {
        Family::Database => run_with_db(cli),
        Family::Lifecycle => run_lifecycle(&cli),
        Family::Machine => run_machine(&cli),
        Family::Report => run_report(&cli),
        #[cfg(feature = "code")]
        Family::Code => run_code(&cli),
        #[cfg(feature = "memory")]
        Family::Memory => run_memory(&cli),
        #[cfg(feature = "library")]
        Family::Library => run_library(&cli),
        Family::Front => misrouted(&cli.command),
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
        if flags.has_db {
            bail!("--db cannot be combined with --agent; run them separately");
        }
        #[cfg(feature = "memory")]
        return crate::install::memory(dry_run, Some(name));
        #[cfg(not(feature = "memory"))]
        bail!("this build has no Footnote Memory for {name}");
    }
    if flags.has_db && (flags.memory || flags.lean || flags.remove_rtk) {
        bail!(
            "--db cannot be combined with --memory, --lean, or --remove-rtk; run them separately"
        );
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
    let shared = crate::mcp::Shared::new_lazy_managed_audit(db, crate::state::audit_path()?);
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

enum UpdateMode<'a> {
    Check,
    Download,
    RefreshPlugins,
    From {
        path: Option<&'a Path>,
        refresh_plugins: bool,
    },
}

fn update_command(mode: UpdateMode<'_>) -> Result<Value> {
    match mode {
        UpdateMode::Check => crate::update::check(),
        UpdateMode::Download => crate::update::download(),
        UpdateMode::RefreshPlugins => Ok(crate::plugins::refresh_after_update(
            &crate::state::state_dir()?,
        )),
        UpdateMode::From {
            path,
            refresh_plugins,
        } => crate::update::update(
            path.ok_or_else(|| anyhow::anyhow!("--from names the new binary"))?,
            refresh_plugins,
        ),
    }
}

/// `classify` sent a command to a family that has no arm for it: a routing bug, reported as an error.
fn misrouted(command: &Action) -> Result<Value> {
    bail!("internal error: no handler for {}", action_name(command))
}

/// Setting Footnote up, serving, updating and removing it.
fn run_lifecycle(cli: &Cli) -> Result<Value> {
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
            no_refresh_plugins,
        } => {
            let mode = if *check {
                UpdateMode::Check
            } else if *download {
                UpdateMode::Download
            } else if *refresh_plugins {
                UpdateMode::RefreshPlugins
            } else {
                UpdateMode::From {
                    path: from.as_deref(),
                    refresh_plugins: !no_refresh_plugins,
                }
            };
            update_command(mode)
        }
        Action::Rollback => crate::update::rollback(),
        other => misrouted(other),
    }
}

/// This machine's state and settings: status, jobs, models, plugins, metrics.
fn run_machine(cli: &Cli) -> Result<Value> {
    match &cli.command {
        Action::Status { memory } => {
            if *memory {
                crate::status::status_memory()
            } else {
                crate::status::status()
            }
        }
        Action::Jobs { action } => jobs_command(action),
        Action::Options => footnote_core::config::options(&crate::state::state_dir()?),
        Action::Models { action } => models_command(action, &cli.db),
        Action::Config { action } => config_command(action),
        Action::Gpu { action } => gpu_command(action),
        Action::Plugins { action } => plugins_command(action),
        Action::Embed { model, kind } => embed_command(model, kind),
        Action::Metrics { top } => crate::metrics::summary(*top),
        other => misrouted(other),
    }
}

/// Searches and reports over files and logs that open no database up front.
fn run_report(cli: &Cli) -> Result<Value> {
    match &cli.command {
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
            diff,
        } => crate::run::output_cli(&crate::run::OutputQuery {
            id: id.clone(),
            grep: grep.clone(),
            head: *head,
            tail: *tail,
            lines: lines.clone(),
            search: search.clone(),
            regex: *regex,
            skip: skip.unwrap_or(0),
            diff: diff
                .as_ref()
                .and_then(|v| (v.len() == 2).then(|| (v[0].clone(), v[1].clone()))),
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
        Action::CacheDiagnose { days, root } => crate::cache_diagnose::run(*days, root),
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
        Action::Readiness { path, json } => crate::readiness::run(path, *json),
        Action::Find {
            query,
            limit,
            no_live_fetch,
        } => crate::find::find(query, usize::from(*limit), !no_live_fetch),
        Action::Pack {
            task,
            root,
            files,
            project,
            budget,
            format,
        } => pack_command(task, root, files, project, *budget, format, &cli.db),
        Action::Corpora { action } => corpora_command(action),
        other => misrouted(other),
    }
}

/// Footnote Code and the project tools built on it.
#[cfg(feature = "code")]
fn run_code(cli: &Cli) -> Result<Value> {
    match &cli.command {
        Action::CodeIndex {
            root,
            deep,
            yes,
            no_install,
            precise_upgrade,
            preview,
        } => {
            if *preview {
                #[cfg(feature = "memory")]
                {
                    Ok(serde_json::to_value(
                        crate::hook::index_offer::preview_index(root)?,
                    )?)
                }
                #[cfg(not(feature = "memory"))]
                {
                    anyhow::bail!("code-index --preview requires the memory feature")
                }
            } else {
                code_index_command(root, *deep, *yes, *no_install, *precise_upgrade)
            }
        }
        Action::CodeIndexOffer { action } => code_index_offer_command(action),
        Action::CodeSync { root, queued } => code_sync_command(root, *queued),
        Action::CodeMap {
            root,
            depth,
            block,
            io,
        } => code_map_command(root, *depth, block.as_deref(), *io),
        Action::CodeIo {
            root,
            target,
            limit,
        } => {
            let (abs, db) = (canonical(root)?, resolve_code_db(root).ok());
            footnote_code::io_map(
                db.as_deref(),
                &abs,
                footnote_code::IoMapOptions {
                    target: target.clone(),
                    limit: usize::from(*limit),
                },
            )
        }
        Action::Stack {
            write: Some(StackWrite::Write { path, yes }),
            ..
        } => crate::stack::write(path, *yes),
        Action::Frame { path, set } => crate::frame::run(path, set, true),
        Action::Stack { path, library, .. } => crate::stack::run(path, library, true),
        Action::CodeImpact {
            name,
            diff,
            root,
            depth,
            limit,
        } => code_impact_command(name.as_deref(), diff.as_deref(), root, *depth, *limit),
        Action::CodeUnresolved {
            target,
            root,
            limit,
        } => footnote_code::unresolved(&code_db_fresh(root)?, target, *limit),
        Action::CodeDead {
            root,
            path,
            confidence,
            status,
            limit,
            offset,
        } => code_dead_command(
            root,
            &footnote_code::DeadSymbolsOptions {
                path: path.clone(),
                confidence: confidence.clone(),
                status: status.clone(),
                limit: *limit,
                offset: *offset,
            },
        ),
        Action::Trace {
            name,
            cut,
            root,
            depth,
            limit,
        } => code_trace_command(name, *cut, root, *depth, *limit),
        Action::CodeUnsafe { root } => code_unsafe_command(root.as_deref()),
        Action::CodeAudit {
            root,
            min_function_tokens,
            min_block_tokens,
            min_block_lines,
            max_complexity,
            base,
            include_tests,
        } => code_audit_command(
            root.as_deref(),
            base.as_deref(),
            footnote_code::AuditOptions {
                min_function_tokens: *min_function_tokens,
                min_block_tokens: *min_block_tokens,
                min_block_lines: *min_block_lines,
                include_tests: *include_tests,
                max_complexity: *max_complexity,
            },
        ),
        Action::CodeBoundaries { root, migrated } => {
            code_boundaries_command(root.as_deref(), migrated)
        }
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
        other => misrouted(other),
    }
}

/// Footnote Memory commands that open their own stores.
#[cfg(feature = "memory")]
fn run_memory(cli: &Cli) -> Result<Value> {
    match &cli.command {
        Action::Projects { action, quick } => projects_command(action, *quick),
        Action::AgentCommit { project } => {
            crate::projects::commit_now(&crate::state::state_dir()?, project)
        }
        Action::AgentAsk { project, cancel } => {
            crate::projects::ask(&crate::state::state_dir()?, project, *cancel)
        }
        Action::Activity { days } => crate::activity::activity(cli.db.as_deref(), *days),
        Action::Gc { apply, json } => crate::clean::gc::run(*apply, *json),
        Action::MemoryReview { limit } => {
            crate::review::review(cli.db.as_deref(), usize::from(*limit))
        }
        Action::Memory {
            action:
                MemoryAction::Health {
                    handoff_ttl,
                    dry_run,
                    last,
                },
        } => crate::memory_health::run(cli.db.as_deref(), *handoff_ttl, *dry_run, *last),
        Action::Memory {
            action: MemoryAction::Recurrences { project, limit },
        } => memory_recurrences_command(&cli.db, project, *limit),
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
            purge,
            compact,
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
            purge,
            compact: *compact,
        }),
        other => misrouted(other),
    }
}

/// Footnote Library commands, including `index` without `--db`.
#[cfg(feature = "library")]
fn run_library(cli: &Cli) -> Result<Value> {
    match &cli.command {
        Action::Crawl {
            url,
            out,
            max_pages,
            exclude,
            concurrency,
        } => crawl_command(url, out, *max_pages, exclude, *concurrency),
        Action::Docs { action } => docs_command(action),
        Action::Skills { action } => skills_command(action),
        Action::Fetch {
            url,
            query,
            section,
            lines,
            fresh,
        } => fetch_command(
            url,
            footnote_library::crawl::Follow {
                query: query.clone(),
                section: section.clone(),
                lines: lines.clone(),
            },
            *fresh,
        ),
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
        other => misrouted(other),
    }
}

#[cfg(feature = "memory")]
fn uses_default_memory_db(command: &Action) -> bool {
    matches!(
        command,
        Action::MemoryList { .. }
            | Action::Experiment { .. }
            | Action::MemoryRecall { .. }
            | Action::MemoryPack { .. }
            | Action::Forget { .. }
            | Action::MemoryRescope { .. }
            | Action::MemoryRestore { .. }
            | Action::Remember { .. }
            | Action::MemoryTag { .. }
    )
}

/// The commands `needs_db` marks as database users: pick the database, open it, run the handler.
fn run_with_db(cli: Cli) -> Result<Value> {
    #[cfg(feature = "memory")]
    let default_mem_db;
    let db = match &cli.db {
        Some(p) => p.as_path(),
        None => {
            #[cfg(feature = "memory")]
            if uses_default_memory_db(&cli.command) {
                default_mem_db = crate::status::memory_db(&crate::state::state_dir()?)?;
                default_mem_db.as_path()
            } else {
                require_db(&cli.db)?
            }
            #[cfg(not(feature = "memory"))]
            require_db(&cli.db)?
        }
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
            batch,
            mode,
            model,
            strict_hybrid,
            limit,
            technology,
            project,
            tested_version,
            status,
            per_source,
            reranker,
            rerank_pool,
        } => {
            if batch.is_some() {
                bail!("internal error: no handler for search-batch");
            }
            let query = query.ok_or_else(|| anyhow::anyhow!("search query is required"))?;
            let filters = crate::records::Filters {
                technology,
                project,
                tested_version,
                status,
                per_source: per_source.map(usize::from),
                only: None,
                only_set: None,
            };
            if reranker.is_some() && mode.as_deref() == Some("lexical") {
                bail!("--reranker cannot be used with --mode lexical");
            }
            let models = search_models(&c, mode.as_deref(), model)?;
            let rerank_cfg = if let Some(ref spec) = reranker {
                if models.is_empty() {
                    bail!("--reranker requires hybrid search (embedding models with live vectors)");
                }
                let state = crate::state::state_dir()?;
                let model_dir = crate::models::resolve_reranker(&state, spec, true)?;
                let pool = rerank_pool.map_or(footnote_search::rerank::DEFAULT_POOL, usize::from);
                Some(footnote_search::rerank::RerankConfig {
                    model_dir,
                    pool,
                    weight: None,
                })
            } else {
                None
            };
            let fetch_limit = match &rerank_cfg {
                Some(rcfg) if limit <= 20 => limit.max(rcfg.pool).min(20),
                _ => limit,
            };
            let mut out = if strict_hybrid {
                if models.is_empty() {
                    if mode.as_deref() == Some("lexical") {
                        bail!("--strict-hybrid cannot be used with --mode lexical");
                    }
                    bail!(
                        "strict hybrid search requires embedding models with live vectors: pass --model or run `footnote rebuild-embeddings`"
                    );
                }
                filters.hybrid_search_strict(&c, &query, fetch_limit, &models)?
            } else if models.is_empty() {
                search(&c, &query, fetch_limit, &filters)?
            } else {
                crate::semantic::search(&c, &query, fetch_limit, &filters, &models)?
            };
            if let Some(ref rcfg) = rerank_cfg {
                rerank_library_results(&c, &mut out, &query, limit, rcfg)?;
            }
            Ok(out)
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
        #[cfg(feature = "library")]
        Action::Stats => {
            let mut v = stats(&c)?;
            v["partial_scans"] = json!(footnote_library::partial_scans(&c)?);
            Ok(v)
        }
        #[cfg(not(feature = "library"))]
        Action::Stats => stats(&c),
        #[cfg(feature = "memory")]
        Action::Remember { model, project } => {
            let items = parse_remember_stdin(std::io::stdin())?;
            let context = if items
                .as_array()
                .is_some_and(|rows| rows.iter().any(|m| m["kind"] == "session"))
            {
                let cwd = std::env::current_dir()?;
                let cwd = cwd.to_string_lossy();
                crate::hook::handoff_key(
                    &cwd,
                    crate::hook::handoff_context_of(&cwd),
                    crate::session_context::Binding::conversation_id_from_env().as_deref(),
                )
            } else {
                None
            };
            let report = crate::memory::remember_with_embed_mode(
                &mut c,
                &items,
                &model,
                "cli",
                project.as_deref(),
                context.as_deref(),
                crate::memory::AsyncEmbedMode::for_cli_from_env(),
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
        Action::Experiment { action } => experiment_command(&c, action),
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
            per_session,
            reranker,
            rerank_pool,
            min_rerank_logit,
        } => memory_recall_command(
            &c,
            db,
            &query,
            project,
            limit,
            &model,
            resident,
            tag,
            infer_tags,
            per_session.map(|n| n as usize),
            reranker,
            rerank_pool,
            min_rerank_logit,
        ),
        // `classify` sends every other command to its family handler.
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
    per_session: Option<usize>,
    reranker: Option<String>,
    rerank_pool: Option<u8>,
    min_rerank_logit: Option<f32>,
) -> Result<Value> {
    if resident {
        let models: Vec<String> = model
            .iter()
            .map(|m| m.to_string_lossy().into_owned())
            .collect();
        let mut payload = json!({
            "query": query,
            "project": project,
            "limit": limit,
            "tags": tag,
            "infer_tags": infer_tags,
            "per_session": per_session,
            "model": if models.is_empty() { Value::Null } else { json!(models) },
        });
        if let Some(ref r) = reranker {
            payload["reranker"] = json!(r);
        }
        if let Some(p) = rerank_pool {
            payload["rerank_pool"] = json!(p);
        }
        if let Some(tau) = min_rerank_logit {
            payload["min_rerank_logit"] = json!(tau);
        }
        crate::daemon::call(db, "footnote_memory_recall", &payload)
    } else {
        let rerank_cfg = if let Some(ref spec) = reranker {
            let state = crate::state::state_dir()?;
            let model_dir = crate::models::resolve_reranker(&state, spec, true)?;
            let pool = rerank_pool.map_or(footnote_search::rerank::DEFAULT_POOL, usize::from);
            Some(footnote_search::rerank::RerankConfig {
                model_dir,
                pool,
                weight: None,
            })
        } else {
            None
        };
        if infer_tags && tag.is_empty() {
            tag = crate::memory::prompt_tags(c, query, project.as_deref())?;
        }
        crate::memory::recall_with_options(
            c,
            query,
            project.as_deref(),
            limit.into(),
            model,
            &tag,
            crate::memory::RecallOptions {
                per_session,
                reranker: rerank_cfg,
                min_rerank_logit,
                ..Default::default()
            },
        )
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
        let db = resolve_code_db(root).ok();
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
pub(crate) fn code_dead_command(
    root: &Path,
    opts: &footnote_code::DeadSymbolsOptions,
) -> Result<Value> {
    let (abs, db) = (canonical(root)?, code_db_fresh(root)?);
    let report = footnote_code::cobol_dead_candidates(&db, &abs)?;
    let mut v = serde_json::to_value(report)?;
    // The language-agnostic pass (#1153) beside the COBOL report, which keeps its keys.
    let (syms, variant_inputs) = crate::code_pool::global_pool().with_conn(&db, |c| {
        Ok((
            footnote_code::dead_symbols_with(c, opts)?,
            footnote_code::query_variant_inputs(c)?,
        ))
    })?;
    let variants = footnote_code::scan_unbuilt_variants(variant_inputs, &abs, 200)?;
    v["symbols"] = syms;
    v["unbuilt_variants"] = variants;
    Ok(v)
}

/// `footnote trace <NAME> --cut`: what deleting the symbol would break and orphan, read-only (#1153).
#[cfg(feature = "code")]
pub(crate) fn code_trace_command(
    name: &str,
    cut: bool,
    root: &Path,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    anyhow::ensure!(
        cut,
        "trace shows what deleting <name> would change: pass --cut (for the callers alone, run `footnote impact <name>`)"
    );
    let db = code_db_fresh(root)?;
    crate::code_pool::global_pool().with_conn(&db, |c| {
        footnote_code::trace_cut(c, &db, name, depth.max(1), limit)
    })
}

#[cfg(feature = "code")]
pub(crate) fn code_unsafe_command(root: Option<&Path>) -> Result<Value> {
    let root = root.unwrap_or_else(|| Path::new("."));
    let (abs, db) = (canonical(root)?, code_db_fresh(root)?);
    let report = footnote_code::c_unsafe_hotspots(&abs, &db)?;
    Ok(serde_json::to_value(report)?)
}

/// `footnote code-audit`: duplicates, complex functions and import cycles under `root`, as JSON; with `base`, only what is
/// new or worse than that revision. Reads the sources directly, so it needs no `code-index` first.
#[cfg(feature = "code")]
pub(crate) fn code_audit_command(
    root: Option<&Path>,
    base: Option<&str>,
    opts: footnote_code::AuditOptions,
) -> Result<Value> {
    let root = canonical(root.unwrap_or_else(|| Path::new(".")))?;
    let report = match base {
        Some(base) => footnote_code::code_audit_since(&root, base, opts)?,
        None => footnote_code::code_audit(&root, opts)?,
    };
    Ok(serde_json::to_value(report)?)
}

#[cfg(feature = "code")]
pub(crate) fn code_boundaries_command(root: Option<&Path>, migrated: &[String]) -> Result<Value> {
    let root = root.unwrap_or_else(|| Path::new("."));
    let db = code_db_fresh(root)?;
    let report = footnote_code::c_module_boundaries(&db, migrated)?;
    Ok(serde_json::to_value(report)?)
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

/// `footnote fetch`: one page, from the 1-hour cache under `<state>/cache/web/` or fetched now (#1004).
#[cfg(feature = "library")]
fn fetch_command(url: &str, follow: footnote_library::crawl::Follow, fresh: bool) -> Result<Value> {
    let state = crate::state::state_dir()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    fetch_in_state(&state, url, &follow, fresh, now)
}

#[cfg(feature = "library")]
fn fetch_in_state(
    state: &std::path::Path,
    url: &str,
    follow: &footnote_library::crawl::Follow,
    fresh: bool,
    now: u64,
) -> Result<Value> {
    anyhow::ensure!(
        crate::docs::crawler_enabled(state),
        "web crawler is disabled (`library.crawler_enabled = false`); enable it with `footnote config set library.crawler_enabled true`"
    );
    let page = footnote_library::crawl::fetch_cached(
        &footnote_library::crawl::Client::default(),
        url,
        &state.join("cache").join("web"),
        fresh,
        now,
    )?;
    let mut answer = footnote_library::crawl::view(&page, follow)?;
    answer["url"] = Value::String(url.to_string());
    Ok(answer)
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
    footnote_core::no_links(&hosts_file)?;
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
        crate::atomic::write_bytes_atomic(&hosts_file, &serde_json::to_vec_pretty(&hosts)?)?;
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
fn experiment_command(c: &rusqlite::Connection, action: ExperimentAction) -> Result<Value> {
    match action {
        ExperimentAction::Record {
            project,
            slot,
            branch,
            commit,
            params,
            metrics,
            metric,
            value,
            status,
            why,
        } => crate::memory::record_experiment(
            c,
            &crate::memory::NewExperiment {
                project: &project,
                slot: &slot,
                branch: branch.as_deref(),
                commit_sha: commit.as_deref(),
                params_json: params.as_deref(),
                metrics_json: metrics.as_deref(),
                primary_metric: metric.as_deref(),
                primary_value: value,
                status: &status,
                why: &why,
            },
        ),
        ExperimentAction::List {
            project,
            slot,
            last,
        } => crate::memory::list_experiments(c, project.as_deref(), slot.as_deref(), Some(last)),
        ExperimentAction::Compare {
            project,
            slot,
            baseline,
            last,
        } => crate::memory::compare_experiments_in_slot(
            c,
            project.as_deref(),
            slot.as_deref(),
            &baseline,
            last,
        ),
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
        DocsAction::Embed { model, skip, dbs } => docs_embed(&state, model, skip, dbs),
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
        DocsAction::Compact {
            apply,
            ntfs_compress,
            ..
        } => crate::docs::compact(&state, *apply, *ntfs_compress),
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

/// `docs embed`: drops the `--skip` libraries first (a failed skip stops the command), then embeds; `--skip` alone
/// embeds nothing.
#[cfg(feature = "library")]
fn docs_embed(state: &Path, model: &[PathBuf], skip: &[String], dbs: &[PathBuf]) -> Result<Value> {
    if !skip.is_empty() {
        let skipped = crate::docs::skip_embed(state, skip)?;
        if dbs.is_empty() && model.is_empty() {
            return Ok(skipped);
        }
    }
    crate::docs::embed(state, dbs, model)
}

/// Largest `skills revise` input: a skill holds 2 MiB and JSON escaping can grow that about six times.
#[cfg(feature = "library")]
const MAX_REVISE_BYTES: u64 = 16 * 1024 * 1024;

/// Largest `remember` stdin payload: 512 KiB (#1052).
#[cfg(feature = "memory")]
const MAX_REMEMBER_BYTES: u64 = 512 * 1024;

/// Read at most `max` bytes of UTF-8; longer input is refused, never cut short.
#[cfg(any(feature = "library", feature = "memory"))]
fn read_capped(reader: impl std::io::Read, max: u64) -> Result<String> {
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(reader, max + 1), &mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= max, "stdin exceeds {max} bytes");
    Ok(String::from_utf8(bytes)?)
}

/// Read and parse `remember` JSON from stdin, refusing payloads above [`MAX_REMEMBER_BYTES`].
#[cfg(feature = "memory")]
fn parse_remember_stdin(reader: impl std::io::Read) -> Result<Value> {
    let input = read_capped(reader, MAX_REMEMBER_BYTES)?;
    Ok(serde_json::from_str(&input)?)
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
            let input = read_capped(std::io::stdin(), MAX_REVISE_BYTES)?;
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
        }) => {
            let mut out =
                crate::plugins::install(&state, name, *yes, from.as_deref(), sig.as_deref())?;
            #[cfg(feature = "memory")]
            if out["installed"] == true && matches!(name.as_str(), "gguf-runtime" | "onnxruntime") {
                out["memory_backfill_started"] =
                    json!(crate::hook::spawn_memory_backfill_if_needed(&state));
            }
            let _ = &mut out;
            Ok(out)
        }
        Some(PluginsAction::Remove { name }) => crate::plugins::remove(&state, name),
        Some(PluginsAction::AddProvider {
            from,
            publisher_key,
            yes,
        }) => crate::plugins::add_provider(&state, from, publisher_key.as_deref(), *yes),
        Some(PluginsAction::Select { id }) => crate::plugins::select_provider(&state, id),
        Some(PluginsAction::Reset) => crate::plugins::reset_provider(&state),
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

#[cfg(all(feature = "code", feature = "memory"))]
fn code_index_offer_command(action: &CodeIndexOfferAction) -> Result<Value> {
    let state = crate::state::state_dir()?;
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    match action {
        CodeIndexOfferAction::Status { root } => {
            let pref = crate::hook::index_offer::read_pref(&state, root)?;
            let suppressed = pref
                .as_ref()
                .is_some_and(|p| crate::hook::index_offer::is_suppressed(p, now_unix));
            Ok(json!({ "suppressed": suppressed, "pref": pref }))
        }
        CodeIndexOfferAction::Later { root } => {
            let pref = crate::hook::index_offer::set_later(&state, root, now_unix, None)?;
            Ok(serde_json::to_value(pref)?)
        }
        CodeIndexOfferAction::Ignore { root } => {
            let pref = crate::hook::index_offer::set_ignore(&state, root, now_unix)?;
            Ok(serde_json::to_value(pref)?)
        }
        CodeIndexOfferAction::Revoke { root } => {
            let removed = crate::hook::index_offer::revoke_pref(&state, root)?;
            Ok(json!({ "removed": removed }))
        }
    }
}

#[cfg(all(feature = "code", not(feature = "memory")))]
fn code_index_offer_command(_action: &CodeIndexOfferAction) -> Result<Value> {
    anyhow::bail!("code-index-offer requires the memory feature")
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
    let state = crate::state::state_dir()?;
    code_index_command_in(&state, root, deep, yes, no_install, precise_upgrade)
}

#[cfg(feature = "code")]
#[allow(clippy::fn_params_excessive_bools)]
fn code_index_command_in(
    state: &Path,
    root: &Path,
    deep: bool,
    yes: bool,
    no_install: bool,
    precise_upgrade: bool,
) -> Result<Value> {
    use std::io::IsTerminal;
    let abs = canonical(root)?;
    let db = code_db_in(state, root)?;
    if precise_upgrade {
        return footnote_code::upgrade_precise(&abs, &db);
    }
    let (mut out, spawn_precise) = if deep {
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
    {
        if let Ok(auto) = crate::docs_auto::on_code_index(state, &abs) {
            out["auto_docs"] = auto;
        }
    }
    if !footnote_code::plugin_path_in(state).is_file() {
        let skipped_cpp_files = footnote_code::detect_cpp_sources(&abs);
        if skipped_cpp_files > 0 {
            out["skipped_cpp_files"] = json!(skipped_cpp_files);
            out["cpp_module_hint"] = json!("footnote plugins install lang-cpp --yes");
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
        | Action::MemoryRescope { .. }
        | Action::Experiment {
            action: ExperimentAction::Record { .. },
        } => true,
        Action::Propose { .. } | Action::Validate { .. } | Action::RebuildEmbeddings { .. } => true,
        _ => false,
    }
}
/// Collapse `.` and `..` lexically without resolving symlinks or adding a Windows `\\?\` prefix.
#[cfg(feature = "code")]
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(clean.components().next_back(), Some(Component::Normal(_))) {
                    clean.pop();
                }
            }
            part => clean.push(part),
        }
    }
    clean
}

#[cfg(feature = "code")]
pub(crate) fn canonical(root: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(root)
        .map_err(|e| anyhow::anyhow!("project folder {}: {e}", root.display()))?;
    Ok(normalize_lexical(&abs))
}

#[cfg(feature = "code")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodeView {
    Full,
    Body,
    Targeted,
}

#[cfg(all(feature = "code", feature = "memory"))]
pub(crate) fn code_project(root: &Path) -> Option<String> {
    let p = crate::hook::project_of(&root.to_string_lossy());
    (!p.is_empty()).then_some(p)
}

#[cfg(all(feature = "code", not(feature = "memory")))]
pub(crate) fn code_project(_root: &Path) -> Option<String> {
    None
}

/// A symbol lookup, with optional source lines and related Memory and Library context.
#[cfg(feature = "code")]
pub(crate) fn code_lookup(root: &Path, name: &str, limit: usize, view: CodeView) -> Result<Value> {
    let db = code_db_fresh(root)?;
    let opts = footnote_code::ReadOptions {
        limit,
        body: match view {
            CodeView::Full => footnote_code::BodyMode::None,
            CodeView::Body => footnote_code::BodyMode::Full,
            CodeView::Targeted => footnote_code::BodyMode::Preview,
        },
        ..footnote_code::ReadOptions::default()
    };
    let (mut v, _stats) = crate::code_pool::global_pool().with_conn(&db, |c| {
        footnote_code::lookup_with_stats_in(c, &db, root, name, opts)
    })?;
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
        let abs_root = canonical(root).unwrap_or_else(|_| root.to_path_buf());
        let project = code_project(&abs_root);
        v["related"] = crate::find::related(name, &files, 3, project.as_deref());
    }
    Ok(v)
}

/// The impact radius plus the memories anchored to the files it reaches ("last time this broke...").
#[cfg(feature = "code")]
pub(crate) fn code_impact(root: &Path, name: &str, depth: usize, limit: usize) -> Result<Value> {
    code_impact_with_db(root, &code_db_fresh(root)?, name, depth, limit)
}

/// [`code_impact`] reusing an already freshly validated code graph path (for batch calls).
#[cfg(feature = "code")]
pub(crate) fn code_impact_with_db(
    root: &Path,
    db: &Path,
    name: &str,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let abs_root = canonical(root).unwrap_or_else(|_| root.to_path_buf());
    let project = code_project(&abs_root);
    let guard = footnote_code::GuardCtx::new(root);
    crate::code_pool::global_pool().with_conn(db, |c| {
        code_impact_in(c, db, Some(&guard), name, depth, limit, project.as_deref())
    })
}

/// [`code_impact`] on an open pooled graph connection and shared [`footnote_code::GuardCtx`].
#[cfg(feature = "code")]
pub(crate) fn code_impact_in(
    c: &rusqlite::Connection,
    db: &Path,
    guard: Option<&footnote_code::GuardCtx<'_>>,
    name: &str,
    depth: usize,
    limit: usize,
    project: Option<&str>,
) -> Result<Value> {
    let mut v = footnote_code::impact_in(c, db, name, depth, limit)?;
    // The same per-definition summary and radius the PreToolUse hook shows before an edit (#417).
    v["radius"] = footnote_code::symbol_impacts_in(c, guard, name)?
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
    v["memories"] = crate::find::related_memories(name, &files, 5, project);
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
    let enabled = footnote_core::config::policy_bool_switch(&state, "memory.enabled", true);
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
    let fetch_limit = limit.max(1).saturating_mul(4).clamp(50, 200);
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
        let mut item = json!({
            "id": m["id"],
            "kind": m["kind"],
            "scope": m["scope"],
            "observed_at": m["observed_at"],
            "tags": m["tags"],
            "text": text,
        });
        crate::memory::carry_external_origin(m, &mut item);
        item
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
/// On Windows, falls back to the pre-#898 exact-case hash when only that file exists on disk so existing graphs stay live.
#[cfg(feature = "code")]
pub(crate) fn code_db_in(state: &Path, root: &Path) -> Result<PathBuf> {
    let abs = canonical(root)?;
    let key = footnote_core::hash(footnote_core::path_hash_key(&abs).as_bytes());
    let db = state.join("code").join(format!("{}.db", &key[..16]));
    #[cfg(windows)]
    if !db.is_file() {
        let legacy_key = footnote_core::hash(abs.to_string_lossy().as_bytes());
        let legacy = state.join("code").join(format!("{}.db", &legacy_key[..16]));
        if legacy != db && legacy.is_file() {
            return Ok(legacy);
        }
    }
    Ok(db)
}

/// One graph per project, in the state folder (never inside the repository), named after the project's canonical path.
#[cfg(feature = "code")]
pub(crate) fn code_db(root: &Path) -> Result<PathBuf> {
    code_db_in(&crate::state::state_dir()?, root)
}

/// Resolve the git main repository root when `root` (or an ancestor) is a linked git worktree.
/// Returns `None` for regular checkouts (`.git` directory), submodules (no `commondir`), or non-git paths.
#[cfg(feature = "code")]
pub(crate) fn worktree_main_root(root: &Path) -> Option<PathBuf> {
    let abs_root = normalize_lexical(&std::path::absolute(root).ok()?);
    for dir in abs_root.ancestors() {
        let dot_git = dir.join(".git");
        let meta = match std::fs::symlink_metadata(&dot_git) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if footnote_core::no_links(&dot_git).is_err()
            || meta.is_dir()
            || !meta.is_file()
            || meta.len() > 4096
        {
            return None;
        }
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let target = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("gitdir:"))?
            .trim();
        if target.is_empty() {
            return None;
        }
        let raw_git_dir = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            dir.join(target)
        };
        if footnote_core::no_links(&raw_git_dir).is_err() {
            return None;
        }
        let git_dir = normalize_lexical(&std::path::absolute(&raw_git_dir).ok()?);
        let commondir_path = git_dir.join("commondir");
        if footnote_core::no_links(&commondir_path).is_err() {
            return None;
        }
        let common_meta = std::fs::symlink_metadata(&commondir_path).ok()?;
        if !common_meta.is_file() || common_meta.len() > 4096 {
            return None;
        }
        let common_text = std::fs::read_to_string(&commondir_path).ok()?;
        let common_rel = common_text.trim();
        if common_rel.is_empty() {
            return None;
        }
        let raw_common = if Path::new(common_rel).is_absolute() {
            PathBuf::from(common_rel)
        } else {
            git_dir.join(common_rel)
        };
        if footnote_core::no_links(&raw_common).is_err() {
            return None;
        }
        let common_dir = normalize_lexical(&std::path::absolute(&raw_common).ok()?);
        if common_dir.file_name() != Some(std::ffi::OsStr::new(".git")) || !common_dir.is_dir() {
            return None;
        }
        // Verify `git_dir` sits strictly inside `<main_root>/.git/worktrees/`.
        let worktrees_dir = common_dir.join("worktrees");
        if footnote_core::no_links(&worktrees_dir).is_err() {
            return None;
        }
        let canon_git_dir = std::fs::canonicalize(&git_dir).ok()?;
        let canon_worktrees = std::fs::canonicalize(&worktrees_dir).ok()?;
        if !canon_git_dir.starts_with(&canon_worktrees) || canon_git_dir == canon_worktrees {
            return None;
        }
        // Verify `<git_dir>/gitdir` points back to `<dir>/.git`.
        let back_gitdir_path = git_dir.join("gitdir");
        if footnote_core::no_links(&back_gitdir_path).is_err() {
            return None;
        }
        let back_meta = std::fs::symlink_metadata(&back_gitdir_path).ok()?;
        if !back_meta.is_file() || back_meta.len() > 4096 {
            return None;
        }
        let back_text = std::fs::read_to_string(&back_gitdir_path).ok()?;
        let back_rel = back_text.trim();
        if back_rel.is_empty() {
            return None;
        }
        let raw_back = if Path::new(back_rel).is_absolute() {
            PathBuf::from(back_rel)
        } else {
            git_dir.join(back_rel)
        };
        if footnote_core::no_links(&raw_back).is_err() {
            return None;
        }
        let canon_back = std::fs::canonicalize(&raw_back).ok()?;
        let canon_dot_git = std::fs::canonicalize(&dot_git).ok()?;
        if canon_back != canon_dot_git {
            return None;
        }
        let main_root = common_dir.parent()?.to_path_buf();
        if main_root == dir {
            return None;
        }
        return Some(main_root);
    }
    None
}

/// Resolve the Code Graph DB for read-only lookups: prefers `root`'s own `code_db`,
/// falling back to `main_root`'s `code_db` when `root` is inside a linked git worktree
/// and only `main_root`'s DB exists on disk.
#[cfg(feature = "code")]
pub(crate) fn resolve_code_db_in(state: &Path, root: &Path) -> Result<PathBuf> {
    let db = code_db_in(state, root)?;
    if db.is_file() {
        return Ok(db);
    }
    if let Some(main_root) = worktree_main_root(root) {
        let main_db = code_db_in(state, &main_root)?;
        if main_db.is_file() {
            return Ok(main_db);
        }
    }
    Ok(db)
}

/// Resolve the Code Graph DB for read-only lookups in the default state directory.
#[cfg(feature = "code")]
pub(crate) fn resolve_code_db(root: &Path) -> Result<PathBuf> {
    resolve_code_db_in(&crate::state::state_dir()?, root)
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
    if !db.is_file() {
        return resolve_code_db(root);
    }
    if footnote_code::sync::autosync_enabled() {
        let abs = canonical(root)?;
        match footnote_code::reconcile(
            &abs,
            &db,
            CODE_SYNC_INLINE,
            std::time::Duration::from_secs(2),
        ) {
            Ok(footnote_code::Reconciled::Synced(_)) => {
                crate::code_pool::global_pool().evict(&db);
            }
            Ok(footnote_code::Reconciled::Background) => {
                crate::code_pool::global_pool().evict(&db);
                let _ = spawn_code_sync(&abs);
            }
            _ => {}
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

/// The text of `--plan`: `-` reads `stdin`, anything else a regular file reached through no link. Both are capped.
#[cfg(feature = "code")]
fn read_refactor_plan(p: &Path, stdin: impl std::io::Read) -> Result<String> {
    use anyhow::Context as _;
    use std::io::Read as _;
    let bytes = if p == Path::new("-") {
        let mut bytes = Vec::new();
        stdin
            .take(footnote_core::MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .context("failed to read JSON refactor plan from stdin")?;
        anyhow::ensure!(
            bytes.len() as u64 <= footnote_core::MAX_FILE,
            "refactor plan on stdin exceeds 16 MiB"
        );
        bytes
    } else {
        footnote_core::bounded_read(p)
            .with_context(|| format!("failed to read refactor plan `{}`", p.display()))?
    };
    String::from_utf8(bytes).context("refactor plan must be UTF-8")
}

/// Writes the `--out` plan file whole, through no link.
#[cfg(feature = "code")]
fn write_refactor_plan(out: &Path, body: &str) -> Result<()> {
    use anyhow::Context as _;
    footnote_core::no_links(out)
        .with_context(|| format!("refusing symlink/reparse point `{}`", out.display()))?;
    // The atomic writer refuses `..`; folding it by name is sound because no component may be a link.
    let clean = normalize_lexical(&std::path::absolute(out)?);
    crate::atomic::write_bytes_atomic(&clean, body.as_bytes())
        .with_context(|| format!("failed to write refactor plan `{}`", out.display()))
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

    let (abs_root, plan) = if let Some(p) = plan_path {
        let raw = read_refactor_plan(p, std::io::stdin().lock())?;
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
        // Fresh graph first: stale line numbers would rewrite the wrong lines (#1120).
        let db = code_db_fresh(&abs_root).ok().filter(|p| p.is_file());
        let plan = plan_refactor(db.as_deref(), &abs_root, kind, target, to)?;
        (abs_root, plan)
    };

    if let Some(out) = out_path {
        write_refactor_plan(out, &serde_json::to_string_pretty(&plan.to_json())?)?;
    }

    if apply {
        let db = resolve_code_db(&abs_root).ok().filter(|p| p.is_file());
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
        Action::Search { batch: Some(_), .. } => "search-batch",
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
        Action::Gc { .. } => "gc",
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
        Action::CodeIndexOffer { .. } => "code-index-offer",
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
        #[cfg(feature = "code")]
        Action::CodeDead { .. } => "code-dead",
        #[cfg(feature = "code")]
        Action::Trace { .. } => "trace",
        #[cfg(feature = "code")]
        Action::CodeUnsafe { .. } => "code-unsafe",
        #[cfg(feature = "code")]
        Action::CodeAudit { .. } => "code-audit",
        #[cfg(feature = "code")]
        Action::CodeBoundaries { .. } => "code-boundaries",
        Action::Options => "options",
        Action::Status { .. } => "status",
        #[cfg(feature = "library")]
        Action::Crawl { .. } => "crawl",
        #[cfg(feature = "library")]
        Action::Fetch { .. } => "fetch",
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
        Action::CacheDiagnose { .. } => "cache-diagnose",
        Action::Find { .. } => "find",
        Action::Pack { .. } => "pack",
        Action::Corpora { .. } => "corpora",
        #[cfg(feature = "library")]
        Action::Docs { .. } => "docs",
        #[cfg(feature = "library")]
        Action::Skills { .. } => "skills",
        #[cfg(feature = "memory")]
        Action::MemoryList { .. } => "memory-list",
        #[cfg(feature = "memory")]
        Action::Experiment { .. } => "experiment",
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
        Action::Readiness { .. } => "readiness",
        Action::AuditPrefix { .. } => "audit-prefix",
        Action::ProseLint { .. } => "prose-lint",
    }
}
/// How many of `records` belong in the combined top `limit` of the two lists, each already in fusion order.
/// A tie goes to the chunk.
fn records_within_limit(results: &[Value], records: &[Value], limit: usize) -> usize {
    let score = |list: &[Value], i: usize| {
        list[i]["fusion_score"]
            .as_f64()
            .or_else(|| list[i]["score"].as_f64())
            .unwrap_or(1.0 - (i as f64) * 0.02)
    };
    let (mut chunks, mut kept) = (0, 0);
    while chunks + kept < limit && kept < records.len() {
        if chunks < results.len() && score(results, chunks) >= score(records, kept) {
            chunks += 1;
        } else {
            kept += 1;
        }
    }
    kept
}

/// Cap `results` and `records` to `limit` together.
fn cap_hits(out: &mut Value, limit: usize, keep_records: usize) {
    if let Some(results) = out["results"].as_array_mut() {
        results.truncate(limit - keep_records);
    }
    if let Some(records) = out.get_mut("records").and_then(Value::as_array_mut) {
        records.truncate(keep_records);
    }
}

/// Rerank top hybrid Library/search hits in place using full chunk text from SQLite while keeping
/// the returned JSON snippet compact, then cap chunks and records to `limit` together and attach
/// `"reranker"`.
pub(crate) fn rerank_library_results(
    c: &rusqlite::Connection,
    out: &mut Value,
    query: &str,
    limit: usize,
    cfg: &footnote_search::rerank::RerankConfig,
) -> Result<()> {
    // Decided from the fusion order, before reranking reorders `results`.
    let keep_records = records_within_limit(
        out["results"].as_array().map_or(&[], Vec::as_slice),
        out["records"].as_array().map_or(&[], Vec::as_slice),
        limit,
    );
    if out["lexical_fallback"] == true
        || out["mode"] == "lexical_fts5"
        || out["mode"] == "lexical_bm25"
    {
        cap_hits(out, limit, keep_records);
        return Ok(());
    }
    let Some(results) = out["results"].as_array_mut() else {
        return Ok(());
    };
    let k = cfg.pool.min(results.len());
    let mut full_texts: std::collections::HashMap<i64, String> =
        std::collections::HashMap::with_capacity(k);
    if k > 0
        && let Ok(mut stmt) = c.prepare_cached("SELECT heading, text FROM chunks WHERE id=?1")
    {
        for hit in &results[..k] {
            if let Some(id) = hit["id"].as_i64()
                && let Ok((heading, text)) = stmt.query_row([id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
            {
                let combined = if heading.is_empty() {
                    text
                } else {
                    format!("{heading}\n{text}")
                };
                full_texts.insert(id, combined);
            }
        }
    }
    let outcome = footnote_search::rerank::rerank_hits(
        cfg,
        query,
        results,
        |h| {
            if let Some(id) = h["id"].as_i64()
                && let Some(full) = full_texts.get(&id)
            {
                return full.clone();
            }
            let heading = h["heading"].as_str().unwrap_or_default();
            let text = h["text"].as_str().unwrap_or_default();
            if heading.is_empty() {
                text.to_string()
            } else {
                format!("{heading}\n{text}")
            }
        },
        |h, idx| {
            h["fusion_score"]
                .as_f64()
                .unwrap_or(1.0 - (idx as f64) * 0.02)
        },
    )?;
    cap_hits(out, limit, keep_records);
    out["reranker"] = outcome.to_json();
    Ok(())
}

/// Models for a search; empty means lexical. Hybrid is the default whenever the corpus has vectors from installed models
/// (it scored higher on every documentation and memory benchmark), so agents need not know model paths.
pub fn search_models(
    c: &rusqlite::Connection,
    mode: Option<&str>,
    model: Vec<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let given = model.into_iter().map(|path| (path, None)).collect();
    Ok(search_models_resolved(c, mode, given)?
        .into_iter()
        .map(|(path, _)| path)
        .collect())
}

/// A model folder to search with, and its identity when choosing it already read one.
pub(crate) type SearchModel = (PathBuf, Option<crate::semantic::ResolvedModel>);

/// `search_models`, keeping what each folder resolved to, so the search does not read its manifest again.
pub(crate) fn search_models_resolved(
    c: &rusqlite::Connection,
    mode: Option<&str>,
    model: Vec<SearchModel>,
) -> Result<Vec<SearchModel>> {
    // `embedded_with` (first three folders whose vectors the database holds), keeping the identities.
    let embedded = |dirs: &mut dyn Iterator<Item = PathBuf>| -> Vec<SearchModel> {
        dirs.filter_map(|d| crate::semantic::resolve(&d).ok())
            .filter(|m| !crate::semantic::embedded_among(c, std::slice::from_ref(m)).is_empty())
            .take(3)
            .map(|m| (m.0.clone(), Some(m)))
            .collect()
    };
    let installed = || -> Vec<SearchModel> {
        // A memory database is searched with the models Memory is configured with (`footnote models use`, as the hook does),
        // not with every installed model that once gave it vectors: in the daemon each one stays in RAM (#517).
        #[cfg(feature = "memory")]
        if footnote_search::store::is_memory_db(c).unwrap_or(false) {
            let configured = crate::state::state_dir()
                .and_then(|s| crate::models::in_use(&s))
                .unwrap_or_default();
            return embedded(
                &mut configured
                    .into_iter()
                    .map(PathBuf::from)
                    .filter(|p| crate::models::is_embedding_model_dir(p)),
            );
        }
        let dir = crate::state::state_dir().map(|s| crate::models::models_dir(&s));
        let mut dirs: Vec<PathBuf> = dir
            .ok()
            .and_then(|d| std::fs::read_dir(d).ok())
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| crate::models::is_embedding_model_dir(p))
            .collect();
        dirs.sort();
        embedded(&mut dirs.into_iter())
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

enum FastPath {
    Version,
    Hook(Option<HookStep>),
    /// A hot command built without clap (#955); it runs on the command thread like a parsed one.
    Cli(Box<Cli>),
}

/// The `--family` values clap accepts for `footnote run`.
const RUN_FAMILIES: &[&str] = &[
    "cargo-test",
    "cargo-build",
    "tests",
    "git",
    "search",
    "linter",
    "listing",
    "generic",
];

/// `footnote run [--raw|--no-store|--no-footer|--raw-stderr|--family <F>|--max-bytes <N>] -- <cmd...>`, the form the
/// agent hook rewrites every shell call to. Any other flag, a repeated flag, a bad family or cap, a missing `--` or an
/// empty command is left to clap (which reports it or prints `--help`).
fn run_fast_path<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Option<Action> {
    let (mut raw, mut no_store, mut no_footer, mut raw_stderr) = (false, false, false, false);
    let mut family: Option<String> = None;
    let mut max_bytes: Option<usize> = None;
    let mut separator = None;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        i += 1;
        let flag = match arg.as_ref().to_str()? {
            "--raw" => &mut raw,
            "--no-store" => &mut no_store,
            "--no-footer" => &mut no_footer,
            "--raw-stderr" => &mut raw_stderr,
            "--family" => {
                let value = args.get(i)?.as_ref().to_str()?;
                if family.is_some() || !RUN_FAMILIES.contains(&value) {
                    return None;
                }
                family = Some(value.to_owned());
                i += 1;
                continue;
            }
            "--max-bytes" => {
                let value = args.get(i)?.as_ref().to_str()?.parse().ok()?;
                if max_bytes.is_some() || value < crate::run::MIN_OUTPUT_CAP {
                    return None;
                }
                max_bytes = Some(value);
                i += 1;
                continue;
            }
            "--" => {
                separator = Some(i);
                break;
            }
            _ => return None,
        };
        if std::mem::replace(flag, true) {
            return None;
        }
    }
    let command = args[separator?..]
        .iter()
        .map(|a| a.as_ref().to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    if command.is_empty() {
        return None;
    }
    Some(Action::Run {
        raw,
        no_store,
        stdin: false,
        rewrite: None,
        family,
        no_footer,
        raw_stderr,
        max_bytes,
        command,
    })
}

/// `footnote mcp` and `footnote --db <path> mcp`, the line every agent's MCP config starts the server with.
fn mcp_fast_path<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Option<Cli> {
    let db = match args {
        [mcp] if mcp.as_ref() == "mcp" => None,
        [flag, path, mcp] if flag.as_ref() == "--db" && mcp.as_ref() == "mcp" => {
            let path = path.as_ref();
            if path.is_empty() || path.to_str().is_some_and(|p| p.starts_with('-')) {
                return None;
            }
            Some(PathBuf::from(path))
        }
        _ => return None,
    };
    Some(Cli {
        db,
        command: Action::Mcp,
    })
}

fn cli_fast_path<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Option<FastPath> {
    match args {
        [flag] if flag.as_ref() == "--version" || flag.as_ref() == "-V" => Some(FastPath::Version),
        [first, rest @ ..] if first.as_ref() == "hook" => hook_fast_path(rest).map(FastPath::Hook),
        [first, rest @ ..] if first.as_ref() == "run" => {
            run_fast_path(rest).map(|command| FastPath::Cli(Box::new(Cli { db: None, command })))
        }
        _ => mcp_fast_path(args).map(|cli| FastPath::Cli(Box::new(cli))),
    }
}

/// Fast-path `footnote --version`/`-V` and `footnote hook [lean|embed]` before spawning an 8 MiB worker thread
/// on non-MSVC targets or building the full ~60-subcommand clap parser. Returns `true` if handled. The `run` and
/// `mcp` fast paths need the big stack, so they are left to `run`, which `main` calls on it.
#[cfg_attr(all(windows, target_env = "msvc"), allow(dead_code))]
pub(crate) fn try_fast_path() -> bool {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match cli_fast_path(&args) {
        Some(FastPath::Version) => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            true
        }
        Some(FastPath::Hook(step)) => {
            run_hook(step.as_ref());
            true
        }
        Some(FastPath::Cli(_)) | None => false,
    }
}

pub fn run() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let cli = match cli_fast_path(&args) {
        Some(FastPath::Cli(cli)) => *cli,
        Some(FastPath::Version) => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return;
        }
        Some(FastPath::Hook(step)) => {
            run_hook(step.as_ref());
            return;
        }
        None => match parse_cli() {
            Some(cli) => cli,
            None => return,
        },
    };
    run_cli(cli);
}

/// Parse `argv` with clap; `None` when it printed `--help`/`--version` (a normal end). A usage error exits with 2.
fn parse_cli() -> Option<Cli> {
    match Cli::try_parse() {
        Ok(c) => Some(c),
        Err(e)
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            print!("{e}");
            None
        }
        Err(e) => {
            println!("{}", json!({"error":e.to_string()}));
            std::process::exit(2);
        }
    }
}

/// `footnote prose-lint`: 0 clean, 1 on a `FAIL` finding, 2 on a usage or read error.
fn prose_lint_command(action: &ProseLintAction) -> i32 {
    use std::io::Write;
    let report = match action {
        ProseLintAction::Check {
            paths,
            profile,
            against,
            pack,
            max_words,
            json,
            sarif,
            no_config,
        } => footnote_prose_lint::check(&footnote_prose_lint::Check {
            paths: paths.clone(),
            profile: profile.clone(),
            packs: pack.clone(),
            against: against.clone(),
            max_words: *max_words,
            format: match (*json, *sarif) {
                (_, true) => footnote_prose_lint::Format::Sarif,
                (true, false) => footnote_prose_lint::Format::Json,
                (false, false) => footnote_prose_lint::Format::Text,
            },
            config: !*no_config,
        }),
        ProseLintAction::Brief { profile } => footnote_prose_lint::brief(profile.as_deref()),
        ProseLintAction::Explain { id, pack } => footnote_prose_lint::explain(id, pack),
        ProseLintAction::Pack {
            action: ProsePackAction::Test { file },
        } => footnote_prose_lint::pack_test(file),
    };
    match report {
        Ok(report) => match std::io::stdout().write_all(report.stdout.as_bytes()) {
            // A reader that closed the pipe (`| head`) has what it wanted.
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => {
                eprintln!("footnote: write prose-lint report: {e}");
                2
            }
            _ => report.code,
        },
        Err(e) => {
            eprintln!("footnote prose-lint: {e}");
            2
        }
    }
}

fn is_text_output(command: &Action) -> bool {
    #[cfg(feature = "memory")]
    let gc_text = matches!(command, Action::Gc { json: false, .. });
    #[cfg(not(feature = "memory"))]
    let gc_text = false;
    gc_text
        || matches!(command, Action::Grep { json: false, .. })
        || matches!(command, Action::Readiness { json: false, .. })
        || matches!(command, Action::Pack { format, .. } if format == "markdown")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorStream {
    Stdout,
    Stderr,
}

fn format_cli_error(
    serving: bool,
    text_output: bool,
    error: &anyhow::Error,
) -> (ErrorStream, String) {
    if serving {
        (
            ErrorStream::Stderr,
            json!({"error": error.to_string()}).to_string(),
        )
    } else if text_output {
        (ErrorStream::Stderr, error.to_string())
    } else {
        (
            ErrorStream::Stdout,
            json!({"error": error.to_string()}).to_string(),
        )
    }
}

fn run_cli(cli: Cli) {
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
    // Plain reports and their own exit codes, like `run`: no JSON envelope, no database.
    if let Action::ProseLint { action } = &cli.command {
        std::process::exit(prose_lint_command(action));
    }
    #[cfg(feature = "library")]
    {
        if let Action::PdfExtract { path, .. } = &cli.command {
            use std::io::Write;
            let written = match path {
                Some(path) => std::io::stdout()
                    .write_all(&footnote_library::extract::pdf_child_envelope(path)),
                // Clap allows no path only with `--serve`.
                None => footnote_library::extract::serve_pdf_extractor(
                    std::io::stdin().lock(),
                    std::io::stdout().lock(),
                ),
            };
            if let Err(e) = written {
                eprintln!("footnote: write pdf-extract output: {e}");
                std::process::exit(1);
            }
            return;
        }
        // Library PDFs always parse in a fresh child of this binary, never in this process (#495).
        // Defer `current_exe()` off non-library code paths (e.g. `status`, `memory-*`, `run`).
        if matches!(
            cli.command,
            Action::Index { .. }
                | Action::Docs { .. }
                | Action::Corpora { .. }
                | Action::Crawl { .. }
                | Action::Serve { .. }
                | Action::Mcp
        ) && let Ok(exe) = std::env::current_exe()
        {
            footnote_library::extract::register_self_pdf_extractor(exe);
        }
    }
    if let Action::Search {
        batch: Some(src), ..
    } = &cli.command
    {
        let code = search_batch::run_cli(cli.db.as_deref(), src);
        if code != 0 {
            std::process::exit(code);
        }
        return;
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
        max_bytes,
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
            max_bytes: *max_bytes,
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
    let text_output = is_text_output(&cli.command);
    let raw_stdout = serving || text_output;
    // No response cap for bulk output by design (`embed`), nor for the inventories the launcher shows whole: a Library
    // with thousands of stale corpora must still list them, so they can be cleared (#122). `corpora prune` cuts its own
    // list of paths.
    let uncapped = matches!(
        cli.command,
        Action::Embed { .. } | Action::Status { .. } | Action::Corpora { .. }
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
            let (stream, line) = format_cli_error(serving, text_output, &e);
            match stream {
                ErrorStream::Stderr => eprintln!("{line}"),
                ErrorStream::Stdout => println!("{line}"),
            }
            std::process::exit(1);
        }
    }
}

#[cfg(all(test, feature = "encryption", windows))]
mod crash_report_tests {
    #[test]
    fn only_a_zero_hresult_counts_as_the_heap_flag_being_set() {
        assert!(super::wer_flag_result(0).is_ok());
        for hr in [1, 0x8007_0057_u32.cast_signed()] {
            let err = super::wer_flag_result(hr).unwrap_err().to_string();
            assert!(err.contains("WerSetFlags"), "{err}");
        }
    }

    #[test]
    fn personal_command_keeps_the_heap_out_of_crash_reports() {
        use windows_sys::Win32::System::ErrorReporting::{
            WER_FAULT_REPORTING_FLAG_NOHEAP, WerGetFlags,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        const CHILD: &str = "FOOTNOTE_TEST_PERSONAL_WER_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "app::crash_report_tests::personal_command_keeps_the_heap_out_of_crash_reports",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let _ = crate::personal::run(&crate::personal::PersonalAction::Status {
            store: temp.path().join("missing"),
        });
        let mut flags = 0;
        // SAFETY: reads this process's own WER flags into a local.
        let hr = unsafe { WerGetFlags(GetCurrentProcess(), &mut flags) };
        assert_eq!(hr, 0);
        assert_ne!(flags & WER_FAULT_REPORTING_FLAG_NOHEAP, 0);
    }

    #[test]
    fn opening_an_encrypted_store_keeps_the_heap_out_of_crash_reports() {
        use windows_sys::Win32::System::ErrorReporting::{
            WER_FAULT_REPORTING_FLAG_NOHEAP, WerGetFlags,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        super::keep_heap_out_of_crash_reports().unwrap();
        let mut flags = 0;
        // SAFETY: reads this process's own WER flags into a local.
        let hr = unsafe { WerGetFlags(GetCurrentProcess(), &mut flags) };
        assert_eq!(hr, 0);
        assert_ne!(flags & WER_FAULT_REPORTING_FLAG_NOHEAP, 0);
    }
}

#[cfg(all(test, feature = "library"))]
mod stdin_and_embed_tests {
    use super::*;

    #[test]
    fn capped_input_is_refused_past_the_limit_and_never_cut() {
        assert_eq!(read_capped(&b"abcd"[..], 4).unwrap(), "abcd");
        let err = read_capped(&b"abcde"[..], 4).unwrap_err();
        assert!(err.to_string().contains("exceeds 4 bytes"), "{err:#}");
        assert!(read_capped(std::io::repeat(b'x'), 4).is_err());
    }

    #[test]
    fn a_failed_skip_is_reported_even_with_libraries_to_embed() {
        let t = tempfile::tempdir().unwrap();
        let skip = ["no-such-library".to_string()];
        let dbs = [t.path().join("docs.db")];
        for dbs in [&dbs[..], &[]] {
            let err = docs_embed(t.path(), &[], &skip, dbs).unwrap_err();
            assert!(
                err.to_string()
                    .contains("no running or queued embedding job"),
                "{err:#}"
            );
        }
    }
}

#[cfg(all(test, feature = "memory"))]
mod remember_stdin_tests {
    use super::*;

    #[test]
    fn oversized_remember_stdin_fails_with_size_limit_error() {
        let prefix = r#"[{"text":""#;
        let suffix = r#"","kind":"fact","scope":"proj","observed_at":"2026-12-25"}]"#;
        let max = MAX_REMEMBER_BYTES as usize;
        let exact_pad = max - prefix.len() - suffix.len();

        let exact = format!("{prefix}{}{suffix}", "a".repeat(exact_pad));
        assert_eq!(exact.len(), max);
        let parsed = parse_remember_stdin(exact.as_bytes()).expect("exact 512 KiB payload passes");
        assert_eq!(parsed.as_array().map(Vec::len), Some(1));

        let oversized = format!("{prefix}{}{suffix}", "a".repeat(exact_pad + 1));
        assert_eq!(oversized.len(), max + 1);
        let err = parse_remember_stdin(oversized.as_bytes())
            .expect_err("payload over 512 KiB must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("exceeds 524288 bytes"),
            "expected explicit size-limit error, got: {msg}"
        );
        assert!(
            !msg.contains("EOF") && !msg.contains("expected"),
            "must not report a JSON truncation parse error: {msg}"
        );
    }
}

#[cfg(test)]
mod classify_tests {
    use super::*;

    /// Parsing the full `Cli` needs the 8 MB stack the command thread gets (#265); a test thread has 2 MB.
    fn classified(args: &[&str]) -> (Family, bool) {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, || {
                    let cli = Cli::try_parse_from(
                        std::iter::once("footnote").chain(args.iter().copied()),
                    )
                    .expect("valid arguments");
                    let has_db = cli.db.is_some();
                    (
                        classify(&cli.command, has_db),
                        needs_db(&cli.command, has_db),
                    )
                })
                .expect("spawn parser thread")
                .join()
                .expect("parser thread")
        })
    }

    #[test]
    fn every_family_keeps_its_database_requirement() {
        // Only the feature-gated rows below extend it.
        #[allow(unused_mut)]
        let mut table: Vec<(&[&str], Family)> = vec![
            (&["--db", "x.db", "stats"], Family::Database),
            (&["stats"], Family::Database),
            (&["--db", "x.db", "search", "q"], Family::Database),
            (&["get", "1"], Family::Database),
            (&["mcp"], Family::Lifecycle),
            (&["--db", "x.db", "mcp"], Family::Lifecycle),
            (&["install"], Family::Lifecycle),
            (&["rollback"], Family::Lifecycle),
            (&["status", "--memory"], Family::Machine),
            (&["jobs"], Family::Machine),
            (&["options"], Family::Machine),
            (&["config", "get"], Family::Machine),
            (&["usage"], Family::Report),
            (&["readiness"], Family::Report),
            (&["corpora"], Family::Report),
            (&["find", "q"], Family::Report),
            (&["hook"], Family::Front),
            (&["search", "--batch", "-"], Family::Front),
            (&["run", "--", "git", "status"], Family::Front),
        ];
        #[cfg(feature = "code")]
        table.extend([
            (&["code-sync"][..], Family::Code),
            (&["stack"][..], Family::Code),
        ]);
        #[cfg(feature = "memory")]
        table.extend([
            (&["memory-list"][..], Family::Database),
            (&["forget", "1"][..], Family::Database),
            (&["projects"][..], Family::Memory),
            (&["activity"][..], Family::Memory),
        ]);
        #[cfg(feature = "library")]
        table.extend([
            (&["index", "docs"][..], Family::Library),
            (&["--db", "x.db", "index", "docs"][..], Family::Database),
            (&["docs", "list"][..], Family::Library),
        ]);
        for (args, family) in table {
            assert_eq!(
                classified(args),
                (family, family == Family::Database),
                "{args:?}"
            );
        }
    }
}

#[cfg(test)]
mod bypass_clap_tests {
    use super::*;

    /// Parse `args` with the full clap tree on a thread with the stack `run` gives it.
    fn clap_parse(args: &[&str]) -> Option<Cli> {
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(move || {
                Cli::try_parse_from(std::iter::once("footnote".to_string()).chain(args)).ok()
            })
            .unwrap()
            .join()
            .unwrap()
    }

    type RunFields = (
        bool,
        bool,
        bool,
        Option<String>,
        Option<String>,
        bool,
        bool,
        Option<usize>,
        Vec<String>,
    );

    fn run_fields(a: &Action) -> Option<RunFields> {
        match a {
            Action::Run {
                raw,
                no_store,
                stdin,
                rewrite,
                family,
                no_footer,
                raw_stderr,
                max_bytes,
                command,
            } => Some((
                *raw,
                *no_store,
                *stdin,
                rewrite.clone(),
                family.clone(),
                *no_footer,
                *raw_stderr,
                *max_bytes,
                command.clone(),
            )),
            _ => None,
        }
    }

    #[test]
    fn window_reads_are_built_without_clap_and_equal_the_parsed_commands() {
        let mut built = 0;
        for read in WINDOW_READS {
            let Some(direct) = window_read_action(read) else {
                // Only a read whose feature is not compiled in is left to clap.
                continue;
            };
            built += 1;
            let parsed = clap_parse(read).expect("clap parses an allowlisted read");
            assert_eq!(
                action_name(&direct),
                action_name(&parsed.command),
                "{read:?}"
            );
            assert!(parsed.db.is_none());
            let same = match (&direct, &parsed.command) {
                (Action::Status { memory: a }, Action::Status { memory: b }) => a == b,
                (Action::Jobs { action: None }, Action::Jobs { action: None }) => true,
                (Action::Corpora { action: None }, Action::Corpora { action: None }) => true,
                (Action::Options, Action::Options) => true,
                (
                    Action::Config {
                        action: ConfigAction::Get { key: a },
                    },
                    Action::Config {
                        action: ConfigAction::Get { key: b },
                    },
                ) => a == b,
                #[cfg(feature = "memory")]
                (Action::MemoryReview { limit: a }, Action::MemoryReview { limit: b }) => a == b,
                #[cfg(feature = "memory")]
                (
                    Action::Projects {
                        action: None,
                        quick: a,
                    },
                    Action::Projects {
                        action: None,
                        quick: b,
                    },
                ) => a == b,
                #[cfg(feature = "memory")]
                (Action::Activity { days: a }, Action::Activity { days: b }) => a == b,
                #[cfg(feature = "memory")]
                (
                    Action::Memory {
                        action:
                            MemoryAction::Health {
                                handoff_ttl: None,
                                dry_run: false,
                                last: a,
                            },
                    },
                    Action::Memory {
                        action:
                            MemoryAction::Health {
                                handoff_ttl: None,
                                dry_run: false,
                                last: b,
                            },
                    },
                ) => a == b,
                #[cfg(feature = "library")]
                (
                    Action::Docs {
                        action: DocsAction::List,
                    },
                    Action::Docs {
                        action: DocsAction::List,
                    },
                ) => true,
                #[cfg(all(feature = "library", feature = "code"))]
                (
                    Action::Docs {
                        action:
                            DocsAction::Auto {
                                project: None,
                                yes: false,
                                no: false,
                                no_embed: false,
                                max_pages: a,
                                model: ma,
                            },
                    },
                    Action::Docs {
                        action:
                            DocsAction::Auto {
                                project: None,
                                yes: false,
                                no: false,
                                no_embed: false,
                                max_pages: b,
                                model: mb,
                            },
                    },
                ) => a == b && ma.is_empty() && mb.is_empty(),
                _ => false,
            };
            assert!(same, "{read:?}");
        }
        assert!(
            built >= 4,
            "the feature-free reads are always built directly"
        );
    }

    #[test]
    fn anything_but_the_exact_reads_is_left_to_clap() {
        for args in [
            &["status"][..],
            &["status", "--memory", "--other"],
            &["jobs", "cancel", "x"],
            &["projects", "add"],
            &["activity", "--days", "3"],
            &["corpora", "prune"],
            &["docs", "add"],
            &["memory", "health"],
            &["memory", "health", "--dry-run"],
            &["memory-review", "--limit", "200"],
            &["config", "get"],
            &["config", "get", "memory.enabled"],
            &["config", "set", "launcher.update_check", "false"],
            &[],
        ] {
            assert!(window_read_action(args).is_none(), "{args:?}");
        }
    }

    #[test]
    fn run_fast_path_matches_clap_on_the_hook_forms() {
        for args in [
            &["run", "--", "cargo", "test"][..],
            &["run", "--raw", "--", "git", "status"],
            &["run", "--no-store", "--no-footer", "--", "ls", "-la"],
            &[
                "run",
                "--raw-stderr",
                "--family",
                "git",
                "--",
                "git",
                "log",
                "--oneline",
            ],
            &[
                "run",
                "--family",
                "cargo-test",
                "--no-footer",
                "--",
                "cargo",
                "test",
                "--",
                "--nocapture",
            ],
            &["run", "--", "--version"],
            &["run", "--max-bytes", "8800", "--", "cargo", "test"],
        ] {
            let Some(FastPath::Cli(fast)) = cli_fast_path(args) else {
                panic!("{args:?} should take the fast path");
            };
            assert!(fast.db.is_none());
            let parsed = clap_parse(args).expect("clap parses it");
            assert_eq!(
                run_fields(&fast.command),
                run_fields(&parsed.command),
                "{args:?}"
            );
            assert!(run_fields(&fast.command).is_some());
        }
    }

    #[test]
    fn run_fast_path_leaves_the_rest_to_clap() {
        for args in [
            &["run"][..],
            &["run", "--help"],
            &["run", "-h"],
            &["run", "--raw"],
            &["run", "--raw", "--"],
            &["run", "cargo", "test"],
            &["run", "--raw", "--raw", "--", "x"],
            &["run", "--family", "bogus", "--", "x"],
            &["run", "--family", "git", "--family", "git", "--", "x"],
            &["run", "--family"],
            &["run", "--family=git", "--", "x"],
            &["run", "--stdin", "--", "x"],
            &["run", "--rewrite", "x", "--", "y"],
            &["run", "--unknown", "--", "x"],
        ] {
            assert!(cli_fast_path(args).is_none(), "{args:?}");
        }
    }

    #[test]
    fn mcp_fast_path_takes_the_server_line_only() {
        let Some(FastPath::Cli(plain)) = cli_fast_path(&["mcp"]) else {
            panic!("mcp");
        };
        assert!(plain.db.is_none() && matches!(plain.command, Action::Mcp));
        let Some(FastPath::Cli(with_db)) = cli_fast_path(&["--db", "m.db", "mcp"]) else {
            panic!("--db m.db mcp");
        };
        assert_eq!(with_db.db.as_deref(), Some(Path::new("m.db")));
        assert!(matches!(with_db.command, Action::Mcp));
        for args in [
            &["mcp", "--help"][..],
            &["--db", "m.db", "mcp", "--help"],
            &["--db", "-x", "mcp"],
            &["--db", "", "mcp"],
            &["--db=m.db", "mcp"],
            &["--db", "m.db"],
            &["--db", "m.db", "serve"],
            &["--help"],
        ] {
            assert!(cli_fast_path(args).is_none(), "{args:?}");
        }
    }
}

#[cfg(all(test, feature = "code"))]
mod refactor_io_tests {
    use super::{read_refactor_plan, write_refactor_plan};
    use std::path::Path;

    const OVER: usize = footnote_core::MAX_FILE as usize + 1;

    #[test]
    fn refactor_plan_reads_a_small_file_and_stdin() {
        let t = tempfile::tempdir().unwrap();
        let plan = t.path().canonicalize().unwrap().join("plan.json");
        std::fs::write(&plan, "{}").unwrap();
        assert_eq!(read_refactor_plan(&plan, std::io::empty()).unwrap(), "{}");
        let stdin = read_refactor_plan(Path::new("-"), &b"{}"[..]).unwrap();
        assert_eq!(stdin, "{}");
    }

    #[test]
    fn refactor_plan_rejects_oversized_file_and_stdin() {
        let t = tempfile::tempdir().unwrap();
        let plan = t.path().canonicalize().unwrap().join("plan.json");
        std::fs::write(&plan, vec![b' '; OVER]).unwrap();
        assert!(read_refactor_plan(&plan, std::io::empty()).is_err());
        let stdin = vec![b' '; OVER];
        assert!(read_refactor_plan(Path::new("-"), stdin.as_slice()).is_err());
    }

    #[test]
    fn refactor_plan_and_out_reject_a_symlinked_file() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().canonicalize().unwrap();
        let real = dir.join("real.json");
        let link = dir.join("plan.json");
        std::fs::write(&real, "{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&real, &link).is_err() {
            return; // no symlink privilege on this machine
        }
        assert!(read_refactor_plan(&link, std::io::empty()).is_err());
        assert!(write_refactor_plan(&link, "[]").is_err());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "{}");
    }

    /// A replaced file leaves its other hard link alone; a write in place would change both.
    #[test]
    fn refactor_out_replaces_the_file_instead_of_writing_in_place() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().canonicalize().unwrap();
        let out = dir.join("nested").join("plan.json");
        write_refactor_plan(&out, "old").unwrap();
        let other = dir.join("other.json");
        std::fs::hard_link(&out, &other).unwrap();
        let through_parent = dir
            .join("nested")
            .join("..")
            .join("nested")
            .join("plan.json");
        write_refactor_plan(&through_parent, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "old");
    }
}

#[cfg(all(test, feature = "library"))]
mod fetch_tests {
    use super::*;

    #[test]
    fn fetch_is_refused_when_the_crawler_is_off_and_caches_nothing() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        footnote_core::config::set(&state, "library.crawler_enabled", "false").unwrap();
        let err = fetch_in_state(
            &state,
            "http://127.0.0.1:9/doc",
            &footnote_library::crawl::Follow::default(),
            false,
            1_000,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("crawler is disabled"), "{err}");
        assert!(!state.join("cache").exists(), "no cache written while off");
    }
}

#[cfg(test)]
mod cli_db_and_stderr_tests {
    use super::*;

    fn on_big_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap();
    }

    #[cfg(feature = "memory")]
    #[test]
    fn remember_and_memory_tag_use_default_memory_db() {
        on_big_stack(|| {
            let remember = Cli::try_parse_from(["footnote", "remember"]).unwrap();
            assert!(uses_default_memory_db(&remember.command));

            let tag = Cli::try_parse_from(["footnote", "memory-tag", "1", "--add", "t"]).unwrap();
            assert!(uses_default_memory_db(&tag.command));

            let stats = Cli::try_parse_from(["footnote", "stats"]).unwrap();
            assert!(!uses_default_memory_db(&stats.command));
        });
    }

    #[test]
    fn install_rejects_db_combined_with_other_targets() {
        let db = Some(PathBuf::from("corpus.db"));
        let err = install_command(
            &db,
            true,
            Some("claude"),
            InstallFlags {
                memory: false,
                lean: false,
                remove_rtk: false,
                add_to_path: false,
                has_db: true,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--db"), "{err}");

        for flags in [
            InstallFlags {
                memory: true,
                lean: false,
                remove_rtk: false,
                add_to_path: false,
                has_db: true,
            },
            InstallFlags {
                memory: false,
                lean: true,
                remove_rtk: false,
                add_to_path: false,
                has_db: true,
            },
            InstallFlags {
                memory: false,
                lean: false,
                remove_rtk: true,
                add_to_path: false,
                has_db: true,
            },
        ] {
            let err = install_command(&db, true, None, flags)
                .unwrap_err()
                .to_string();
            assert!(err.contains("--db"), "{err}");
        }
    }

    #[test]
    fn text_and_markdown_commands_write_plain_errors_to_stderr() {
        on_big_stack(|| {
            let err = anyhow::anyhow!("boom");

            let text_cmds: Vec<Vec<&str>> = vec![
                vec!["footnote", "grep", "pat", "."],
                vec!["footnote", "readiness", "."],
                vec!["footnote", "pack", "--task", "task", "--format", "markdown"],
                #[cfg(feature = "memory")]
                vec!["footnote", "gc"],
            ];
            for args in text_cmds {
                let cli = Cli::try_parse_from(&args).unwrap();
                let serving = matches!(cli.command, Action::Serve { .. } | Action::Mcp);
                let text_output = is_text_output(&cli.command);
                let (stream, line) = format_cli_error(serving, text_output, &err);
                assert_eq!(stream, ErrorStream::Stderr, "args={args:?}");
                assert_eq!(line, "boom", "args={args:?}");
            }

            let json_cmds: Vec<Vec<&str>> = vec![
                vec!["footnote", "grep", "pat", ".", "--json"],
                vec!["footnote", "readiness", ".", "--json"],
                vec!["footnote", "pack", "--task", "task", "--format", "json"],
                #[cfg(feature = "memory")]
                vec!["footnote", "gc", "--json"],
                vec!["footnote", "stats"],
            ];
            for args in json_cmds {
                let cli = Cli::try_parse_from(&args).unwrap();
                let serving = matches!(cli.command, Action::Serve { .. } | Action::Mcp);
                let text_output = is_text_output(&cli.command);
                let (stream, line) = format_cli_error(serving, text_output, &err);
                assert_eq!(stream, ErrorStream::Stdout, "args={args:?}");
                assert_eq!(
                    serde_json::from_str::<Value>(&line).unwrap(),
                    json!({"error": "boom"}),
                    "args={args:?}"
                );
            }

            let mcp = Cli::try_parse_from(["footnote", "mcp"]).unwrap();
            let serving = matches!(mcp.command, Action::Serve { .. } | Action::Mcp);
            let text_output = is_text_output(&mcp.command);
            let (stream, line) = format_cli_error(serving, text_output, &err);
            assert_eq!(stream, ErrorStream::Stderr);
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"error": "boom"})
            );
        });
    }
}

#[cfg(test)]
mod store_and_path_tests {
    use super::*;

    #[test]
    fn personal_dir_uses_platform_memory_db_matching() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ready"), "").unwrap();
        std::fs::write(dir.path().join("key.id"), "").unwrap();

        let lower = dir.path().join("memory.db");
        assert_eq!(personal_dir(&lower), Some(dir.path()));

        let mixed = dir.path().join("Memory.db");
        assert_eq!(personal_dir(&mixed).is_some(), cfg!(windows));

        let other = dir.path().join("other.db");
        assert_eq!(personal_dir(&other), None);
    }

    #[cfg(feature = "code")]
    #[test]
    fn normalize_lexical_preserves_root_and_prefix() {
        assert_eq!(normalize_lexical(Path::new("/../proj")), Path::new("/proj"));
        assert_eq!(normalize_lexical(Path::new("/a/b/../c")), Path::new("/a/c"));
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_lexical(Path::new(r"C:\..\..\proj")),
                Path::new(r"C:\proj")
            );
            assert_eq!(
                normalize_lexical(Path::new(r"C:..\proj")),
                Path::new(r"C:proj")
            );
        }
    }
}

#[cfg(test)]
mod tests;
