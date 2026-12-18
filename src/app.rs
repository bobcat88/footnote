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
        | Action::Experiment { .. }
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
        | Action::Status { .. }
        | Action::Jobs { .. }
        | Action::Corpora { .. }
        | Action::Pack { .. }
        | Action::Find { .. }
        | Action::Usage { .. }
        | Action::Gain { .. }
        | Action::CacheDiagnose { .. }
        | Action::Models { .. }
        | Action::Options
        | Action::Config { .. }
        | Action::Gpu { .. }
        | Action::Plugins { .. }
        | Action::Grep { .. }
        | Action::Readiness { .. }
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
        | Action::CodeIndexOffer { .. }
        | Action::CodeSync { .. }
        | Action::CodeMap { .. }
        | Action::CodeIo { .. }
        | Action::CodeDead { .. }
        | Action::CodeUnsafe { .. }
        | Action::CodeBoundaries { .. }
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
        #[cfg(feature = "code")]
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
        #[cfg(feature = "code")]
        Action::CodeIndexOffer { action } => code_index_offer_command(action),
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
        Action::CodeDead { root } => code_dead_command(root),
        #[cfg(feature = "code")]
        Action::CodeUnsafe { root } => code_unsafe_command(root.as_deref()),
        #[cfg(feature = "code")]
        Action::CodeBoundaries { root, migrated } => {
            code_boundaries_command(root.as_deref(), migrated)
        }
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
        Action::Status { memory } => {
            if *memory {
                crate::status::status_memory()
            } else {
                crate::status::status()
            }
        }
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
            | Action::Experiment { .. }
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
    per_session: Option<usize>,
) -> Result<Value> {
    if resident {
        let models: Vec<String> = model
            .iter()
            .map(|m| m.to_string_lossy().into_owned())
            .collect();
        crate::daemon::call(
            db,
            "footnote_memory_recall",
            &json!({"query": query, "project": project, "limit": limit, "tags": tag, "infer_tags": infer_tags, "per_session": per_session, "model": if models.is_empty() { Value::Null } else { json!(models) }}),
        )
    } else {
        if infer_tags && tag.is_empty() {
            tag = crate::memory::prompt_tags(c, query)?;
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
pub(crate) fn code_dead_command(root: &Path) -> Result<Value> {
    let (abs, db) = (canonical(root)?, code_db_fresh(root)?);
    let report = footnote_code::cobol_dead_candidates(&db, &abs)?;
    Ok(serde_json::to_value(report)?)
}

#[cfg(feature = "code")]
pub(crate) fn code_unsafe_command(root: Option<&Path>) -> Result<Value> {
    let root = root.unwrap_or_else(|| Path::new("."));
    let (abs, db) = (canonical(root)?, code_db_fresh(root)?);
    let report = footnote_code::c_unsafe_hotspots(&abs, &db)?;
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
    let enabled = footnote_core::config::product_settings_arc(&state, "memory")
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

/// Resolve the git main repository root when `root` (or an ancestor) is a linked git worktree.
/// Returns `None` for regular checkouts (`.git` directory), submodules (no `commondir`), or non-git paths.
#[cfg(feature = "code")]
pub(crate) fn worktree_main_root(root: &Path) -> Option<PathBuf> {
    let abs_root = std::path::absolute(root).ok()?;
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
        let git_dir = std::path::absolute(&raw_git_dir).ok()?;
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
        let common_dir = std::path::absolute(&raw_common).ok()?;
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
        let db = resolve_code_db(&abs_root).ok().filter(|p| p.is_file());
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
        Action::CodeUnsafe { .. } => "code-unsafe",
        #[cfg(feature = "code")]
        Action::CodeBoundaries { .. } => "code-boundaries",
        Action::Options => "options",
        Action::Status { .. } => "status",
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

enum FastPath {
    Version,
    Hook(Option<HookStep>),
}

fn cli_fast_path<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Option<FastPath> {
    match args {
        [flag] if flag.as_ref() == "--version" || flag.as_ref() == "-V" => Some(FastPath::Version),
        [first, rest @ ..] if first.as_ref() == "hook" => hook_fast_path(rest).map(FastPath::Hook),
        _ => None,
    }
}

/// Fast-path `footnote --version`/`-V` and `footnote hook [lean|embed]` before spawning an 8 MiB worker thread
/// on non-MSVC targets or building the full ~60-subcommand clap parser. Returns `true` if handled.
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
        None => false,
    }
}

pub fn run() {
    if try_fast_path() {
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
        if let Action::PdfExtract { path } = &cli.command {
            use std::io::Write;
            let bytes = footnote_library::extract::pdf_child_envelope(path);
            if let Err(e) = std::io::stdout().write_all(&bytes) {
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
        || matches!(cli.command, Action::Readiness { json: false, .. })
        || matches!(&cli.command, Action::Pack { format, .. } if format == "markdown");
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

    #[test]
    fn cli_fast_path_handles_version_and_hooks_only() {
        assert!(matches!(
            cli_fast_path(&["--version"]),
            Some(FastPath::Version)
        ));
        assert!(matches!(cli_fast_path(&["-V"]), Some(FastPath::Version)));
        assert!(matches!(
            cli_fast_path(&["hook"]),
            Some(FastPath::Hook(None))
        ));
        assert!(matches!(
            cli_fast_path(&["hook", "lean"]),
            Some(FastPath::Hook(Some(HookStep::Lean)))
        ));
        for args in [
            &["--version", "extra"][..],
            &["-V", "--help"],
            &["status", "--version"],
            &["status", "--memory"],
            &["--help"],
        ] {
            assert!(cli_fast_path(args).is_none(), "{args:?}");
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
            &["status", "--memory"],
            &["install"],
            &["usage"],
            &["config", "get"],
            &["options"],
            &["readiness"],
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

#[cfg(test)]
mod window_read_tests {
    use super::*;

    fn parse_read_table(source: &str, const_name: &str) -> Vec<Vec<String>> {
        let marker = format!("const {const_name}: &[&[&str]] = &[");
        let start = source
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {const_name}"));
        let body = &source[start + marker.len()..];
        let end = body.find("];").expect("unterminated read table");
        body[..end]
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                let inner = line.strip_prefix("&[")?.strip_suffix("],")?;
                let items = inner
                    .split(',')
                    .map(|part| part.trim().trim_matches('"').to_string())
                    .collect::<Vec<_>>();
                Some(items)
            })
            .collect()
    }

    #[test]
    fn window_reads_match_launcher_daemon_reads() {
        let launcher_src = include_str!("../apps/launcher/src-tauri/src/daemon.rs");
        let launcher_reads = parse_read_table(launcher_src, "READS");
        let engine_reads: Vec<Vec<String>> = WINDOW_READS
            .iter()
            .map(|r| r.iter().map(|s| (*s).to_string()).collect())
            .collect();
        assert_eq!(engine_reads, launcher_reads);
    }

    #[test]
    fn status_memory_is_a_window_read_and_full_status_is_not() {
        let s = |a: &[&str]| a.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(is_window_read(&s(&["status", "--memory"])));
        assert!(!is_window_read(&s(&["status"])));
        assert!(!is_window_read(&s(&["status", "--other"])));
    }

    #[cfg(feature = "code")]
    #[test]
    fn linked_worktree_falls_back_to_main_root_code_db_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let main_repo = tmp.path().join("main-repo");
        let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
        let wt_root = tmp.path().join("wt1");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt_root).unwrap();
        std::fs::write(
            wt_root.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_git.join("gitdir"),
            format!("{}\n", wt_root.join(".git").display()),
        )
        .unwrap();

        let main_db = super::code_db_in(&state, &main_repo).unwrap();
        std::fs::create_dir_all(main_db.parent().unwrap()).unwrap();
        std::fs::write(&main_db, b"main-db").unwrap();

        assert_eq!(super::worktree_main_root(&wt_root), Some(main_repo.clone()));
        assert_eq!(
            super::resolve_code_db_in(&state, &wt_root).unwrap(),
            main_db
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn linked_worktree_prefers_own_code_db_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let main_repo = tmp.path().join("main-repo");
        let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
        let wt_root = tmp.path().join("wt1");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt_root).unwrap();
        std::fs::write(
            wt_root.join(".git"),
            "gitdir: ../main-repo/.git/worktrees/wt1\n",
        )
        .unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_git.join("gitdir"),
            format!("{}\n", wt_root.join(".git").display()),
        )
        .unwrap();

        let main_db = super::code_db_in(&state, &main_repo).unwrap();
        let wt_db = super::code_db_in(&state, &wt_root).unwrap();
        std::fs::create_dir_all(main_db.parent().unwrap()).unwrap();
        std::fs::write(&main_db, b"main-db").unwrap();
        std::fs::write(&wt_db, b"wt-db").unwrap();

        assert_eq!(super::resolve_code_db_in(&state, &wt_root).unwrap(), wt_db);
    }

    #[cfg(feature = "code")]
    #[test]
    fn regular_repo_has_no_worktree_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let repo = tmp.path().join("regular-repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        assert_eq!(super::worktree_main_root(&repo), None);
        let expected = super::code_db_in(&state, &repo).unwrap();
        assert_eq!(super::resolve_code_db_in(&state, &repo).unwrap(), expected);
    }

    #[cfg(feature = "code")]
    #[test]
    fn worktree_main_root_rejects_forged_commondir_and_missing_backpointer() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        std::fs::create_dir_all(main_repo.join(".git").join("worktrees").join("wt1")).unwrap();

        // 1. Forged `.git` pointing to a local `.gd` whose `commondir` points to `main_repo/.git`
        // (not under `main_repo/.git/worktrees/`).
        let forged_local = tmp.path().join("forged-local");
        let forged_gd = forged_local.join(".gd");
        std::fs::create_dir_all(&forged_gd).unwrap();
        std::fs::write(forged_local.join(".git"), "gitdir: ./.gd\n").unwrap();
        std::fs::write(
            forged_gd.join("commondir"),
            format!("{}\n", main_repo.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            forged_gd.join("gitdir"),
            format!("{}\n", forged_local.join(".git").display()),
        )
        .unwrap();
        assert_eq!(
            super::worktree_main_root(&forged_local),
            None,
            "git_dir outside <main_root>/.git/worktrees/ must be rejected"
        );

        // 2. `.git` points into `<main_root>/.git/worktrees/wt1`, but `wt1/gitdir` back-pointer
        // is missing or points elsewhere.
        let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        let forged_no_back = tmp.path().join("forged-no-back");
        std::fs::create_dir_all(&forged_no_back).unwrap();
        std::fs::write(
            forged_no_back.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        assert_eq!(
            super::worktree_main_root(&forged_no_back),
            None,
            "missing <git_dir>/gitdir back-pointer must be rejected"
        );

        let other = tmp.path().join("other-wt");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        std::fs::write(
            wt_git.join("gitdir"),
            format!("{}\n", other.join(".git").display()),
        )
        .unwrap();
        assert_eq!(
            super::worktree_main_root(&forged_no_back),
            None,
            "mismatched <git_dir>/gitdir back-pointer must be rejected"
        );
        assert_eq!(
            super::worktree_main_root(&other),
            Some(main_repo.clone()),
            "legitimate worktree with matching back-pointer must succeed"
        );
    }
}

#[cfg(all(test, feature = "code"))]
mod cpp_detect_tests {
    use super::*;

    #[test]
    fn code_index_reports_skipped_cpp_files_and_hint_when_lang_cpp_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("main.cpp"), "int main() { return 0; }\n").unwrap();
        std::fs::write(project.join("util.hpp"), "struct Helper {};\n").unwrap();
        std::fs::write(project.join("lib.rs"), "pub fn ok() {}\n").unwrap();

        let out = code_index_command_in(&state, &project, false, false, true, false).unwrap();
        assert_eq!(out["skipped_cpp_files"], 2);
        assert_eq!(
            out["cpp_module_hint"],
            "footnote plugins install lang-cpp --yes"
        );
        assert!(!footnote_code::plugin_path_in(&state).exists());
    }

    #[test]
    fn code_index_omits_cpp_hint_when_no_cpp_files_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("lib.rs"), "pub fn ok() {}\n").unwrap();

        let out = code_index_command_in(&state, &project, false, false, true, false).unwrap();
        assert!(out.get("skipped_cpp_files").is_none(), "{out}");
        assert!(out.get("cpp_module_hint").is_none(), "{out}");
    }

    #[test]
    fn code_index_omits_cpp_hint_when_lang_cpp_is_installed() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("main.cpp"), "int main() { return 0; }\n").unwrap();
        let plugin = footnote_code::plugin_path_in(&state);
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(&plugin, b"fake-lang-cpp").unwrap();

        let out = code_index_command_in(&state, &project, false, false, true, false).unwrap();
        assert!(out.get("skipped_cpp_files").is_none(), "{out}");
        assert!(out.get("cpp_module_hint").is_none(), "{out}");
    }
}
