use super::{
    SCHEMA, SpanIndex, TempFileGuard, deep, kind, line_of, members, merge_macro_calls,
    merge_test_roles, normalize_rel_path, package, scip, short_name, sweep_temps, sync, ts,
    unique_temp_path, validate_scip_doc,
};
use crate::symbol_ids::{HIGH_WATER_KEY, SymbolIds};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// What to tell someone without the Rust indexer.
pub const INSTALL_INDEXER: &str = "Footnote Code needs rust-analyzer to read Rust projects: install it with `rustup component add rust-analyzer`";
pub(crate) const INSTALL_TS: &str = "Footnote Code needs scip-typescript to read TypeScript projects: install it with `npm install -g @sourcegraph/scip-typescript`";
pub(crate) const INSTALL_PY: &str = "Footnote Code needs scip-python to read Python projects: install it with `npm install -g @sourcegraph/scip-python`";

/// The compiler-grade indexer for a project, chosen from its marker files (#110). Footnote never writes into the project: a
/// TypeScript or JavaScript project needs its own tsconfig.json (scip-typescript's --infer-tsconfig would write one there).
pub(crate) struct Indexer {
    pub(crate) name: &'static str,
    pub(crate) program: &'static str,
    pub(crate) args: Vec<std::ffi::OsString>,
    pub(crate) install: &'static str,
}

/// The arguments that start scip-python through Node on Windows: the loader shim (#224), then the package's entry file beside the
/// npm launcher `shim`. `None` when that package is not there. Indexing and `version_probe` both start it this way.
pub(crate) fn scip_python_loader_args(shim: &Path) -> Option<Vec<std::ffi::OsString>> {
    let entry = shim
        .parent()?
        .join("node_modules/@sourcegraph/scip-python/index.js");
    entry.is_file().then(|| {
        vec![
            "-e".into(),
            include_str!("scip_python_windows.cjs").into(),
            node_path(entry),
        ]
    })
}

/// `entry` as Node's `require` can load it. PATH lookups return canonical `\\?\C:\...` paths, which Node 22 cannot load
/// (`EISDIR: lstat 'C:'`), so a drive path drops that prefix; any other path is passed unchanged.
fn node_path(entry: PathBuf) -> std::ffi::OsString {
    if let Some(rest) = entry.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && rest.as_bytes().get(1..3) == Some(b":\\")
    {
        return rest.into();
    }
    entry.into_os_string()
}

/// The environment `name` runs in: scip-python gets a PATH without the Microsoft Store `python3` stub (#332).
pub(crate) fn apply_indexer_env(cmd: &mut std::process::Command, name: &str) {
    if let Some(path) = (name == "scip-python").then(without_python_stub).flatten() {
        cmd.env("PATH", path);
    }
}

/// The command that asks the indexer launcher `resolved` (found on PATH as `launcher`, e.g. `scip-python`) for its version, started
/// exactly as indexing starts it (same program, loader shim and environment), so `footnote status` reports an indexer usable
/// when `code-index` can run it. `None` when it cannot be started that way (Node or the scip-python package is missing).
#[must_use]
pub fn version_probe(launcher: &str, resolved: &Path) -> Option<std::process::Command> {
    let mut cmd = if launcher == "scip-python" && cfg!(windows) {
        let mut cmd = std::process::Command::new(deep::resolve_in_env("node", &[])?);
        cmd.args(scip_python_loader_args(resolved)?);
        cmd
    } else {
        std::process::Command::new(resolved)
    };
    apply_indexer_env(&mut cmd, launcher);
    cmd.arg("--version");
    Some(cmd)
}

#[cfg(test)]
pub(crate) mod version_probe_tests {
    use super::*;

    /// A npm-style install: a launcher that always fails when run bare (as scip-python does on Node 26, #403) and the package
    /// entry the loader shim runs, which succeeds when asked for `--version`.
    #[cfg(windows)]
    fn fake_scip_python(dir: &Path) -> PathBuf {
        let launcher = dir.join("scip-python.cmd");
        std::fs::write(
            &launcher,
            "@exit /b 1
",
        )
        .unwrap();
        let pkg = dir.join("node_modules/@sourcegraph/scip-python");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("index.js"),
            "process.exit(process.argv.includes('--version') ? 0 : 2);
",
        )
        .unwrap();
        launcher
    }

    #[cfg(windows)]
    #[test]
    fn scip_python_is_probed_through_the_loader_shim_like_indexing() {
        if deep::resolve_in_env("node", &[]).is_none() {
            eprintln!("Node not installed: skipped");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        // Canonical, as the PATH lookup indexing uses returns it: a `\\?\` path Node cannot `require`.
        let launcher = fake_scip_python(t.path()).canonicalize().unwrap();
        let bare = std::process::Command::new(&launcher)
            .arg("--version")
            .output()
            .unwrap();
        assert!(!bare.status.success(), "the bare launcher must fail");
        let out = version_probe("scip-python", &launcher)
            .expect("a probe command")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[cfg(windows)]
    #[test]
    fn scip_python_without_its_package_cannot_be_probed() {
        let t = tempfile::tempdir().unwrap();
        let launcher = t.path().join("scip-python.cmd");
        std::fs::write(
            &launcher,
            "@exit /b 0
",
        )
        .unwrap();
        assert!(version_probe("scip-python", &launcher).is_none());
    }

    #[test]
    fn other_indexers_run_their_own_launcher() {
        let cmd = version_probe("rust-analyzer", Path::new("ra-launcher")).unwrap();
        assert_eq!(cmd.get_program(), "ra-launcher");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["--version"]);
    }
}

pub(crate) fn indexer(root: &Path, out: &Path) -> Result<Indexer> {
    let has = |f: &str| root.join(f).is_file();
    if has("Cargo.toml") {
        return Ok(Indexer {
            name: "rust-analyzer scip",
            program: "rust-analyzer",
            args: vec!["scip".into(), root.into(), "--output".into(), out.into()],
            install: INSTALL_INDEXER,
        });
    }
    if has("tsconfig.json") {
        return Ok(Indexer {
            name: "scip-typescript",
            // On Windows npm installs a .cmd launcher; `deep::resolve_tool` finds it through PATHEXT.
            program: "scip-typescript",
            args: vec![
                "index".into(),
                "--no-progress-bar".into(),
                "--output".into(),
                out.into(),
            ],
            install: INSTALL_TS,
        });
    }
    if [
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "requirements.txt",
    ]
    .iter()
    .any(|f| has(f))
    {
        let name = root
            .file_name()
            .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned());
        let mut args = Vec::new();
        if cfg!(windows) {
            // Resolve the global npm package beside its PATH shim, never from the project being indexed.
            args = deep::resolve_in_env("scip-python", &[root])
                .and_then(|shim| scip_python_loader_args(&shim))
                .with_context(|| INSTALL_PY)?;
        }
        args.extend([
            "index".into(),
            ".".into(),
            "--project-name".into(),
            name.into(),
            // Without it scip-python asks git for a version and, outside a repository, crashes on the first module (#216).
            "--project-version".into(),
            "HEAD".into(),
            "--output".into(),
            out.into(),
        ]);
        return Ok(Indexer {
            name: "scip-python",
            program: if cfg!(windows) { "node" } else { "scip-python" },
            args,
            install: INSTALL_PY,
        });
    }
    if has("package.json") {
        bail!(
            "{}: a JavaScript project needs a tsconfig.json (with allowJs) for Footnote Code; Footnote never writes one into your project",
            root.display()
        );
    }
    bail!(
        "{}: no Cargo.toml, tsconfig.json or Python project file; Footnote Code reads Rust, TypeScript/JavaScript and Python",
        root.display()
    )
}

/// Build the graph of `root` into `db` (written beside it, then renamed: a reader never sees half a graph). The precise pass runs
/// when the project's compiler indexer is installed and succeeds; otherwise the tree-sitter base layer builds the graph and the
/// answer's `upgrade` says what would make it precise (CODE-GRAPH-DESIGN.md section 12). Waits for a running sync of the graph.
pub fn index(root: &Path, db: &Path) -> Result<Value> {
    let _lock = sync::lock(db)?;
    build_locked(root, db, Build::Auto)
}

/// Fast two-speed `code-index`: builds or syncs the parser graph immediately and reports whether a detached `--precise-upgrade`
/// should upgrade it to a compiler graph in the background. Keeps synchronous behavior for `FOOTNOTE_CODE_PARSER=1` and `FOOTNOTE_CODE_SCIP`.
pub fn index_fast(root: &Path, db: &Path) -> Result<(Value, bool)> {
    if std::env::var_os("FOOTNOTE_CODE_PARSER").is_some_and(|v| v == "1") {
        let _lock = sync::lock(db)?;
        return Ok((build_locked(root, db, Build::Parser)?, false));
    }
    if std::env::var_os("FOOTNOTE_CODE_SCIP").is_some() {
        let _lock = sync::lock(db)?;
        return Ok((build_locked(root, db, Build::Auto)?, false));
    }
    let started = Instant::now();
    let _lock = sync::lock(db)?;
    // A warm graph is patched, not rebuilt (#245): check the existing DB before walking the whole repo with
    // `Snapshot::take`. A compiler graph is patched while its indexer is still there, a parser graph always (its files
    // with a stored fact are not read again). `NEEDS_FULL` falls through to the full build below.
    if db.is_file()
        && let Some(warm_paths) = sync::warm_paths(db)
        && let Some(warm) = sync::warm_summary_paths(db, &warm_paths)
        && warm.tracked
    {
        let probe = precise_probe(root, &warm_paths);
        if (warm.origin == "resolved" || (warm.origin == "compiler" && probe.is_ok()))
            && let Ok(sync_res) = sync::sync_patch_locked(root, db)
            && sync_res["sync"] != sync::NEEDS_FULL
            && let Some(after_paths) = sync::warm_paths(db)
            && let Some(after) = sync::warm_summary_paths(db, &after_paths)
            && after.origin == warm.origin
        {
            let compiler = after.origin == "compiler";
            let need_precise = if compiler {
                after.reparsed > 0 || sync_res["changed"].as_u64().unwrap_or(0) > 0
            } else {
                probe.is_ok()
            };
            let mut out = json!({
                "root": root,
                "db": db,
                "indexer": if compiler { "compiler (synced)" } else { "tree-sitter (synced)" },
                "origin": after.origin,
                "also_parsed": 0,
                "files": after.files,
                "symbols": after.symbols,
                "references": after.references,
                "precise_upgrade": if need_precise { "background" } else { "up_to_date" },
                "total_ms": started.elapsed().as_millis(),
            });
            if !compiler && let Err(hint) = &probe {
                // As the full build answers: no compiler indexer, so the answer says what would make the graph precise.
                if let Some(o) = out.as_object_mut() {
                    o.remove("precise_upgrade");
                }
                out["upgrade"] = json!(hint);
            }
            // From the graph, not the sync: "nothing changed" and "stamps refreshed" read no file, yet the cut still holds.
            if let Some(why) = &after.truncated {
                out["truncated"] = json!(sync::truncated_note(why));
            } else if !sync_res["truncated"].is_null() {
                out["truncated"] = sync_res["truncated"].clone();
            }
            return Ok((out, need_precise));
        }
    }
    let snap = sync::Snapshot::take(root);
    let probe = precise_probe(root, &snap.all);
    let mut out = build_locked_with_snap(root, db, Build::Parser, Some(snap))?;
    match probe {
        Ok(()) => {
            out["precise_upgrade"] = json!("background");
            Ok((out, true))
        }
        Err(hint) => {
            out["upgrade"] = json!(hint);
            Ok((out, false))
        }
    }
}

/// Pass 2 of two-speed `code-index`: run compiler indexers without holding `<graph>.lock`, then merge fresh compiler
/// documents under a brief lock without reverting files modified while indexing ran.
pub fn upgrade_precise(root: &Path, db: &Path) -> Result<Value> {
    let Some(_plock) = sync::try_lock_precise(db)? else {
        return Ok(json!({"precise_upgrade": "already running"}));
    };
    if !root.is_dir() || !db.is_file() {
        return Ok(json!({"precise_upgrade": "skipped", "reason": "project or graph removed"}));
    }
    let started = Instant::now();
    let before_sha = sync::read_doc_shas(db);
    let snap_before_all = sync::warm_paths(db)
        .filter(|paths| !paths.is_empty())
        .unwrap_or_else(|| sync::Snapshot::take(root).all);
    let scip_file = std::path::absolute(unique_temp_path(db, "scip")?)?;
    let _scip_guard = TempFileGuard::new(scip_file.clone());
    let (name, scip_docs, report) = match precise(root, &snap_before_all, &scip_file) {
        Ok(res) => res,
        Err(e) => {
            return Ok(json!({"precise_upgrade": "skipped", "reason": format!("{e:#}")}));
        }
    };
    if !root.is_dir() || !db.is_file() {
        return Ok(json!({"precise_upgrade": "skipped", "reason": "project or graph removed"}));
    }
    let _lock = sync::lock(db)?;
    if !root.is_dir() || !db.is_file() {
        return Ok(json!({"precise_upgrade": "skipped", "reason": "project or graph removed"}));
    }
    sweep_temps(db);
    let project = project_name(root);
    let snap_after = sync::Snapshot::take(root);
    let mut store = sync::Store::open(db, false)?;
    let mut parsed = ts::index_with(root, &project, snap_after.all.clone(), &mut store)?;
    let ig = ts::load_footnote_ignore(root);
    let keep = |d: &scip::Document| {
        normalize_rel_path(&d.path).is_ok_and(|p| !ts::is_ignored_rel(&ig, &p))
    };
    let sha_after: HashMap<String, String> = parsed
        .seen
        .iter()
        .map(|s| (s.path.clone(), s.sha.clone()))
        .collect();
    let mut fresh_scip = Vec::new();
    let mut stale_scip = HashSet::new();
    let mut stale_scip_docs = Vec::new();
    for d in scip_docs.into_iter().filter(keep) {
        let Ok(norm) = normalize_rel_path(&d.path) else {
            continue;
        };
        let same_hash = match (before_sha.get(&norm), sha_after.get(&norm)) {
            (Some(b), Some(a)) => b == a,
            (None, Some(_)) => before_sha.is_empty(),
            _ => before_sha.is_empty() && root.join(&norm).is_file(),
        };
        if same_hash {
            fresh_scip.push(d);
        } else {
            stale_scip.insert(norm);
            stale_scip_docs.push(d);
        }
    }
    if fresh_scip.is_empty() {
        return Ok(json!({
            "precise_upgrade": "skipped",
            "reason": "all compiler files changed during pass",
        }));
    }
    let extra = std::mem::take(&mut parsed.docs);
    let (split, digests) = reconcile_precise_upgrade_docs(
        &mut fresh_scip,
        stale_scip_docs,
        extra,
        keep,
        &mut stale_scip,
    );
    let mut out = write_and_replace_locked(BuildWrite {
        root,
        db,
        started,
        snap: &snap_after,
        store: &mut store,
        name,
        docs: fresh_scip,
        origin: "compiler",
        split,
        upgrade: None,
        report,
        parsed: Some(parsed),
        digests,
        parser_failed: None,
        reparsed_paths: &stale_scip,
    })?;
    out["precise_upgrade"] = json!("done");
    Ok(out)
}

/// Fast PATH/marker probe before spawning `--precise-upgrade` (zero subprocesses).
pub(crate) fn precise_probe(root: &Path, files: &[String]) -> std::result::Result<(), String> {
    let all = roots_in(root, files);
    if all.is_empty() {
        return Err(indexer(root, Path::new("x")).err().map_or_else(
            || "no compiler indexer installed".to_string(),
            |e| format!("{e:#}"),
        ));
    }
    let mut first_err: Option<String> = None;
    for sub in all {
        let dir = if sub.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&sub)
        };
        match indexer(&dir, Path::new("x")) {
            Ok(ix) => {
                if deep::resolve_in_env(ix.program, &[&dir, root]).is_some() {
                    return Ok(());
                }
                first_err.get_or_insert_with(|| ix.install.to_string());
            }
            Err(e) => {
                first_err.get_or_insert_with(|| format!("{e:#}"));
            }
        }
    }
    Err(first_err.unwrap_or_else(|| "no compiler indexer installed".to_string()))
}

/// A parser-only build of `root` into `db`, even when a compiler indexer is installed: the reference a synced parser graph
/// must equal (#416), and what `FOOTNOTE_CODE_PARSER=1` makes `index` do.
pub fn index_parser(root: &Path, db: &Path) -> Result<Value> {
    let _lock = sync::lock(db)?;
    build_locked(root, db, Build::Parser)
}

/// Which passes a full build runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Build {
    /// The precise pass when it works, else the parser.
    Auto,
    /// The parser only.
    Parser,
}

/// The project's own package name in parser symbols: the root folder's name.
pub(crate) fn project_name(root: &Path) -> String {
    root.file_name().map_or_else(
        || "project".into(),
        |n| n.to_string_lossy().replace(' ', "_"),
    )
}

/// Rename a finished graph over the old one. Windows refuses while a reader has the old file open, so it retries for up to
/// two seconds (readers hold a graph for one query).
pub(crate) fn replace_db(building: &Path, db: &Path) -> Result<()> {
    let started = Instant::now();
    loop {
        let mut backup = None;
        let mut moved = Vec::new();
        let attempt = (|| -> Result<()> {
            // Callers hold the graph's lock. SQLite sidecars belong to the old graph and must be
            // out of the way before the new graph is visible.
            for suffix in ["-journal", "-wal", "-shm"] {
                let mut name = db.as_os_str().to_owned();
                name.push(suffix);
                let original = PathBuf::from(name);
                match std::fs::metadata(&original) {
                    Ok(meta) if meta.is_file() => {}
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(e).with_context(|| format!("inspect {}", original.display()));
                    }
                }
                let dir = match &backup {
                    Some(dir) => dir,
                    None => {
                        let parent = db.parent().filter(|p| !p.as_os_str().is_empty());
                        backup.insert(
                            tempfile::Builder::new()
                                .prefix(".code-sidecars-")
                                .tempdir_in(parent.unwrap_or(Path::new(".")))?,
                        )
                    }
                };
                let saved = dir.path().join(suffix);
                std::fs::rename(&original, &saved)
                    .with_context(|| format!("move aside {}", original.display()))?;
                moved.push((original, saved));
            }
            std::fs::rename(building, db).with_context(|| format!("replace {}", db.display()))
        })();
        let Err(mut error) = attempt else {
            if let Some(dir) = backup
                && let Err(e) = dir.close()
            {
                eprintln!(
                    "replaced {}, but could not remove old sidecars: {e}",
                    db.display()
                );
            }
            return Ok(());
        };
        let retry = error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
        // Restore before waiting to retry so the old graph keeps its journal between attempts.
        let mut restore_failed = false;
        for (original, saved) in moved.into_iter().rev() {
            if let Err(e) = std::fs::rename(&saved, &original) {
                restore_failed = true;
                error = error.context(format!(
                    "restore {} from {}: {e}",
                    original.display(),
                    saved.display()
                ));
            }
        }
        if restore_failed && let Some(dir) = backup {
            // A failed restore can leave the only copy of a sidecar in this directory.
            drop(dir.keep());
        }
        if restore_failed
            || !retry
            || !db.is_file()
            || started.elapsed() >= std::time::Duration::from_secs(2)
        {
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// `index` with the graph's lock already held (`sync` falls back to it).
pub(crate) fn build_locked(root: &Path, db: &Path, mode: Build) -> Result<Value> {
    build_locked_with_snap(root, db, mode, None)
}

pub(crate) fn build_locked_with_snap(
    root: &Path,
    db: &Path,
    mode: Build,
    pre_snap: Option<sync::Snapshot>,
) -> Result<Value> {
    let started = Instant::now();
    let parent = db.parent().context("database path")?;
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)?;
    }
    let mode = if mode == Build::Auto
        && std::env::var_os("FOOTNOTE_CODE_PARSER").is_some_and(|v| v == "1")
    {
        Build::Parser
    } else {
        mode
    };
    sweep_temps(db);
    let scip_file = std::path::absolute(unique_temp_path(db, "scip")?)?;
    let _scip_guard = TempFileGuard::new(scip_file.clone());
    let project = project_name(root);
    // Folders, candidate files and inputs are stamped before any source is read: a later change shows as out of date.
    let snap = pre_snap.unwrap_or_else(|| sync::Snapshot::take(root));
    let mut store = sync::Store::open(db, true)?;
    // Opt-in overlay: a SCIP index that is already there (rust-analyzer, scip-typescript, scip-python, scip-java) is read as the
    // compiler graph instead of running an indexer; the parser still fills the files it does not cover. A bad file is an error.
    let (ready, mut pre_parsed) = if mode == Build::Parser {
        (Err(anyhow::anyhow!("parser build")), None)
    } else if let Some(f) = std::env::var_os("FOOTNOTE_CODE_SCIP") {
        let bytes = read_index(Path::new(&f), deep::MAX_INDEX_BYTES)
            .with_context(|| format!("FOOTNOTE_CODE_SCIP {}", Path::new(&f).display()))?;
        (
            Ok((
                "existing SCIP index".to_string(),
                scip::read(&bytes)?,
                vec![],
            )),
            None,
        )
    } else {
        // Overlap compiler indexer subprocess (~2-4s) with tree-sitter parsing (~150-300ms).
        std::thread::scope(|scope| {
            let precise_job = scope.spawn(|| precise(root, &snap.all, &scip_file));
            let parsed_res = ts::index_with(root, &project, snap.all.clone(), &mut store);
            let precise_res = precise_job
                .join()
                .map_err(|_| anyhow::anyhow!("compiler indexer thread panicked"))
                .and_then(|r| r);
            (precise_res, Some(parsed_res))
        })
    };
    let ig = ts::load_footnote_ignore(root);
    let keep = |d: &scip::Document| {
        normalize_rel_path(&d.path).is_ok_and(|p| !ts::is_ignored_rel(&ig, &p))
    };
    let mut replay_guard = (mode == Build::Parser).then(sync::ReplayGuard::install_capture);
    let (name, mut docs, origin, upgrade, report, mut parsed) = match ready {
        Ok((name, docs, report)) => (name, docs, "compiler", None, report, None),
        Err(e) => {
            let mut p = match pre_parsed.take() {
                Some(res) => res?,
                None => ts::index_with(root, &project, snap.all.clone(), &mut store)?,
            };
            let docs = std::mem::take(&mut p.docs);
            let upgrade = (mode == Build::Auto).then(|| format!("{e:#}"));
            (
                "tree-sitter".into(),
                docs,
                "resolved",
                upgrade,
                vec![],
                Some(p),
            )
        }
    };
    let orig_docs_len = docs.len();
    docs.retain(keep);
    if docs.len() != orig_docs_len {
        replay_guard = None;
    }
    let mut parser_failed: Option<String> = None;
    // A mixed project: the precise indexer reads one language; the parser adds every other file, its links graded `resolved`.
    let mut split = docs.len();
    let mut digests = HashMap::new();
    if origin == "compiler" {
        let parsed_res = match pre_parsed.take() {
            Some(res) => res,
            None => ts::index_with(root, &project, snap.all.clone(), &mut store),
        };
        match parsed_res {
            Err(e) => parser_failed = Some(format!("{e:#}")),
            Ok(mut p) => {
                let extra = std::mem::take(&mut p.docs);
                (split, digests) = merge_parser_overlay(&mut docs, extra, keep);
                parsed = Some(p);
            }
        }
    }
    let no_reparsed = HashSet::new();
    let out = write_and_replace_locked(BuildWrite {
        root,
        db,
        started,
        snap: &snap,
        store: &mut store,
        name,
        docs,
        origin,
        split,
        upgrade,
        report,
        parsed,
        digests,
        parser_failed,
        reparsed_paths: &no_reparsed,
    });
    drop(replay_guard);
    out
}

/// Translate parser symbol IDs for files that changed during `--precise-upgrade` and downgrade
/// fresh compiler docs whose cross-file targets disappeared, preserving cross-file edges.
pub(crate) fn reconcile_precise_upgrade_docs(
    fresh_scip: &mut Vec<scip::Document>,
    stale_scip_docs: Vec<scip::Document>,
    extra: Vec<scip::Document>,
    keep: impl Fn(&scip::Document) -> bool,
    stale_scip: &mut HashSet<String>,
) -> (usize, HashMap<String, String>) {
    let mut translate_map: HashMap<String, String> = HashMap::new();
    let mut gone: HashSet<String> = HashSet::new();
    {
        let extra_by_path: HashMap<String, &scip::Document> = extra
            .iter()
            .filter_map(|d| normalize_rel_path(&d.path).ok().map(|p| (p, d)))
            .collect();
        for k in &stale_scip_docs {
            let Ok(norm) = normalize_rel_path(&k.path) else {
                continue;
            };
            let mapped = extra_by_path
                .get(&norm)
                .map(|p| sync::map_defs(p, k, false))
                .unwrap_or_default();
            let still: HashSet<&String> = mapped.values().collect();
            for (_, _, _, sym) in sync::def_names(k) {
                if !still.contains(&sym) {
                    gone.insert(sym);
                }
            }
            translate_map.extend(mapped);
        }
        if !gone.is_empty() {
            fresh_scip.retain(|d| {
                let refers_gone = d
                    .occurrences
                    .iter()
                    .any(|o| o.roles & scip::DEFINITION == 0 && gone.contains(&o.symbol));
                if refers_gone && let Ok(norm) = normalize_rel_path(&d.path) {
                    if let Some(p) = extra_by_path.get(&norm) {
                        translate_map.extend(sync::map_defs(p, d, true));
                    }
                    stale_scip.insert(norm);
                    return false;
                }
                true
            });
        }
        for k in fresh_scip.iter() {
            if let Ok(norm) = normalize_rel_path(&k.path)
                && let Some(p) = extra_by_path.get(&norm)
            {
                translate_map.extend(sync::map_defs(p, k, true));
            }
        }
    }
    let (split, digests) = merge_parser_overlay(fresh_scip, extra, keep);
    for d in &mut fresh_scip[split..] {
        if let Ok(norm) = normalize_rel_path(&d.path)
            && stale_scip.contains(&norm)
        {
            sync::translate_in_place(d, &translate_map);
        }
    }
    (split, digests)
}

/// Fold parser documents (`merge_macro_calls`, `merge_test_roles`) onto SCIP-covered files and append uncovered files.
pub(crate) fn merge_parser_overlay(
    docs: &mut Vec<scip::Document>,
    mut extra: Vec<scip::Document>,
    keep: impl Fn(&scip::Document) -> bool,
) -> (usize, HashMap<String, String>) {
    let covered: HashSet<String> = docs
        .iter()
        .filter_map(|d| normalize_rel_path(&d.path).ok())
        .collect();
    extra.retain(keep);
    let digests = sync::digests(&extra);
    let (inside, outside): (Vec<_>, Vec<_>) =
        extra.into_iter().partition(|d| covered.contains(&d.path));
    merge_macro_calls(docs, &inside);
    merge_test_roles(docs, &inside);
    let split = docs.len();
    docs.extend(outside);
    (split, digests)
}

pub(crate) struct BuildWrite<'a> {
    pub(crate) root: &'a Path,
    pub(crate) db: &'a Path,
    pub(crate) started: Instant,
    pub(crate) snap: &'a sync::Snapshot,
    pub(crate) store: &'a mut sync::Store,
    pub(crate) name: String,
    pub(crate) docs: Vec<scip::Document>,
    pub(crate) origin: &'a str,
    pub(crate) split: usize,
    pub(crate) upgrade: Option<String>,
    pub(crate) report: Vec<Value>,
    pub(crate) parsed: Option<ts::Parsed>,
    pub(crate) digests: HashMap<String, String>,
    pub(crate) parser_failed: Option<String>,
    pub(crate) reparsed_paths: &'a HashSet<String>,
}

/// Write a built or precisely upgraded graph into a temp file, record sync metadata/compiler store, and atomically rename.
pub(crate) fn write_and_replace_locked(b: BuildWrite<'_>) -> Result<Value> {
    let also_parsed = b.docs.len() - b.split;
    let indexer_ms = b.started.elapsed().as_millis();
    let building = unique_temp_path(b.db, "building")?;
    let mut building_guard = TempFileGuard::new(building.clone());
    let flags: Vec<bool> = (0..b.docs.len())
        .map(|i| b.origin == "compiler" && i < b.split)
        .collect();
    let truncated = b.parsed.as_ref().and_then(|p| p.truncated);
    let known: HashMap<String, String> = b
        .parsed
        .as_ref()
        .map(|p| {
            p.seen
                .iter()
                .map(|s| (s.path.clone(), s.sha.clone()))
                .collect()
        })
        .unwrap_or_default();
    // A full index is also the recovery path for an unreadable graph. Preserve IDs
    // when the previous graph can supply them, then release it before the rename.
    let previous = crate::query::open_read_only(b.db)
        .ok()
        .and_then(|graph| SymbolIds::read(&graph).ok())
        .unwrap_or_default();
    let (counts, mut conn) = write_known_open(
        &building, b.root, &b.docs, b.origin, &flags, &known, previous,
    )?;
    // Change tracking needs the parser's view of every file; a compiler graph whose parser pass failed stays untracked.
    if let Some(p) = &b.parsed {
        let canon_root = std::fs::canonicalize(b.root).ok();
        let mut seen_paths: HashSet<String> = HashSet::new();
        let mut compiler_docs = Vec::new();
        let mut rows: Vec<sync::DocRow> = Vec::new();
        for (d, &compiler) in b.docs.iter().zip(&flags) {
            let known_doc = normalize_rel_path(&d.path)
                .ok()
                .and_then(|rel| known.get(&rel).map(|sha| (rel, sha.clone())));
            let Some((path, sha)) =
                known_doc.or_else(|| validate_scip_doc(b.root, canon_root.as_deref(), &d.path))
            else {
                continue;
            };
            if !seen_paths.insert(path.clone()) {
                continue;
            }
            if compiler {
                compiler_docs.push((path.clone(), sha.clone(), d));
            }
            rows.push(sync::DocRow {
                digest: b.digests.get(&path).cloned().unwrap_or_default(),
                kind: if compiler {
                    sync::DocKind::Compiler
                } else if b.reparsed_paths.contains(&path) {
                    sync::DocKind::Reparsed
                } else {
                    sync::DocKind::Parser
                },
                path,
                sha,
            });
        }
        sync::record_on_conn(
            &mut conn,
            &sync::Record {
                snapshot: b.snap,
                seen: &p.seen,
                skipped: &p.skipped,
                docs: &rows,
                precise_at: (b.origin == "compiler").then(footnote_core::now_secs_i64),
                truncated,
            },
        )?;
        b.store.put_compiler(&compiler_docs)?;
        b.store.commit(&p.seen)?;
    } else if let Some(e) = &b.parser_failed {
        // Untracked: syncs back off for `sync::PARSER_RETRY_SECS` instead of rebuilding after every edit or query.
        conn.execute(
            "INSERT OR REPLACE INTO meta VALUES('parser_failed_at', ?1)",
            [footnote_core::now_secs_i64().to_string()],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO meta VALUES('parser_failed', ?1)",
            [e.as_str()],
        )?;
    }
    // A full rebuild compacts the graph it is about to publish (#1092). A file-backed copy keeps a large graph out of memory.
    // With no journal a failed VACUUM leaves `building` unusable, so the error stops the rename.
    conn.execute_batch("PRAGMA temp_store = FILE; VACUUM;")
        .context("compact the rebuilt graph")?;
    drop(conn);
    replace_db(&building, b.db)?;
    building_guard.disarm();
    if b.origin == "resolved" && b.parsed.is_some() {
        sync::commit_pending_replay(b.db, b.snap.at, b.docs);
    }
    sync::forget_check(b.db);
    let mut out = json!({"root": b.root, "db": b.db, "indexer": b.name, "origin": b.origin, "also_parsed": also_parsed, "files": counts.0, "symbols": counts.1,
        "references": counts.2, "indexer_ms": indexer_ms, "total_ms": b.started.elapsed().as_millis()});
    if b.store.global_hits() > 0 {
        out["facts_cache_hits"] = json!(b.store.global_hits());
    }
    if let Some(u) = b.upgrade {
        out["upgrade"] = json!(u);
    }
    if let Some(e) = b.parser_failed {
        out["untracked"] = json!(format!(
            "the parser pass failed, so this graph cannot be synced and edits show only as `stale`: {e}"
        ));
    }
    if !b.report.is_empty() {
        out["roots"] = json!(b.report);
    }
    if let Some(why) = truncated {
        out["truncated"] = json!(sync::truncated_note(why));
    }
    Ok(out)
}

/// Where compiler indexers run: the root when it has a marker file, plus every top-level Rust project in a subfolder (a Tauri
/// app's `src-tauri`, `crates/<name>`), so a project whose Rust is not at the top still gets a compiler graph (#218).
pub(crate) fn roots(root: &Path) -> Vec<String> {
    roots_in(root, &ts::candidates(root))
}

/// `roots` over a file list the caller already took (`ts::candidates(root)`), so a build walks the repository once.
pub(crate) fn roots_in(root: &Path, files: &[String]) -> Vec<String> {
    const VENDORED: &[&str] = &[
        "vendor",
        "third_party",
        "dependencies",
        "node_modules",
        "target",
    ];
    let mut cargo: Vec<String> = files
        .iter()
        .filter_map(|p| {
            Some(
                p.strip_suffix("Cargo.toml")?
                    .trim_end_matches('/')
                    .to_string(),
            )
        })
        .filter(|d| {
            d.split('/')
                .all(|s| !s.starts_with('.') && !VENDORED.contains(&s))
        })
        .collect();
    cargo.sort();
    let mut out: Vec<String> = Vec::new();
    for d in cargo {
        // Keep the topmost folder only: a workspace's member crates are indexed with it.
        if !out
            .iter()
            .any(|o| o.is_empty() || d.starts_with(&format!("{o}/")))
        {
            out.push(d);
        }
    }
    if !out.iter().any(String::is_empty) && indexer(root, Path::new("x")).is_ok() {
        out.insert(0, String::new());
    }
    out.truncate(8); // shortcut: 8 roots at most, each a full compiler run; raise when a monorepo needs more.
    out
}

/// The precise pass over every root: each indexer's documents, paths made relative to `root`. Fails only when no root worked.
pub(crate) fn precise(
    root: &Path,
    files: &[String],
    scip_file: &Path,
) -> Result<(String, Vec<scip::Document>, Vec<Value>)> {
    let (mut names, mut docs, mut report, mut first_err) =
        (Vec::new(), Vec::new(), Vec::new(), None);
    let all = roots_in(root, files);
    if all.is_empty() {
        indexer(root, scip_file)?; // no marker anywhere: its message says which files Footnote looks for
    }
    // An indexer that cannot start (not installed, or blocked by Windows Application Control: os error 4551) fails the same
    // way in every root. It is tried once: a blocked build raises one system alert, not one per root.
    let mut cannot_start: Vec<&str> = Vec::new();
    for sub in all {
        let dir = if sub.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&sub)
        };
        let ix = indexer(&dir, scip_file).ok();
        if let Some(ix) = &ix
            && cannot_start.contains(&ix.name)
        {
            report.push(json!({"root": sub, "error": format!("{} not run again: it could not start in an earlier root", ix.name)}));
            continue;
        }
        match precise_at(root, &dir, scip_file) {
            Ok((name, found)) => {
                report.push(json!({"root": sub, "indexer": name, "files": found.len()}));
                if !names.contains(&name) {
                    names.push(name);
                }
                docs.extend(found.into_iter().filter_map(|mut d| {
                    let norm = normalize_rel_path(&d.path).ok()?;
                    d.path = if sub.is_empty() {
                        norm
                    } else {
                        format!("{sub}/{norm}")
                    };
                    Some(d)
                }));
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if let Some(ix) = ix
                    && (msg == ix.install || msg.contains("os error 4551"))
                {
                    cannot_start.push(ix.name);
                }
                report.push(json!({"root": sub, "error": msg}));
                first_err.get_or_insert(e);
            }
        }
    }
    if names.is_empty() {
        return Err(first_err.unwrap_or_else(|| anyhow::anyhow!("no compiler indexer ran")));
    }
    Ok((names.join(" + "), docs, report))
}

/// scip-python asks for `python3` first, and on Windows that is often the Microsoft Store stub, which exits 9009 (#332). When it
/// does not run, the PATH for scip-python without the stub's folder, so it falls back to `python`; otherwise nothing changes.
pub(crate) fn without_python_stub() -> Option<std::ffi::OsString> {
    if !cfg!(windows) {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    let dirs: Vec<_> = std::env::split_paths(&path).collect();
    // Absolute entries only: a relative one would run a `python3.exe` from the project being indexed.
    let stub = dirs
        .iter()
        .find(|d| d.is_absolute() && d.join("python3.exe").is_file())?;
    let runs = deep::run_limited(
        std::process::Command::new(stub.join("python3.exe")).args(["-c", "pass"]),
        std::time::Duration::from_secs(30),
        None,
    )
    .is_ok_and(|o| o.status.success());
    (!runs).then(|| std::env::join_paths(dirs.iter().filter(|d| *d != stub)).ok())?
}

/// Ancestor directories from `root` up to `project` inclusive, never stepping above `project`.
pub(crate) fn ancestors_up_to(project: &Path, root: &Path) -> Vec<PathBuf> {
    let walk = |base: &Path, leaf: &Path| -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut cur = Some(leaf);
        while let Some(dir) = cur {
            dirs.push(dir.to_path_buf());
            if dir == base {
                break;
            }
            cur = dir.parent();
        }
        dirs
    };
    if root.starts_with(project) {
        return walk(project, root);
    }
    if let (Ok(canon_project), Ok(canon_root)) = (project.canonicalize(), root.canonicalize())
        && canon_root.starts_with(&canon_project)
    {
        return walk(&canon_project, &canon_root);
    }
    vec![root.to_path_buf()]
}

/// Whether a directory entry exists at `path` (without following symlinks, treating non-`NotFound` errors as present).
pub(crate) fn path_entry_exists(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// Remove `path` only when it is a plain non-symlink regular file (never touching directories, symlinks, or junctions).
pub(crate) fn remove_created_plain_file(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let ft = meta.file_type();
        if !ft.is_symlink() && ft.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Isolation decisions for `rust-analyzer scip` Cargo artifacts (#616).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoIsolationPlan {
    pub(crate) isolate_target: bool,
    pub(crate) isolate_lockfile: bool,
    pub(crate) fallback_lockfiles: Vec<PathBuf>,
}

impl CargoIsolationPlan {
    pub(crate) fn for_root(
        project: &Path,
        root: &Path,
        cargo_target_dir: Option<&std::ffi::OsStr>,
        cargo_lockfile_path: Option<&std::ffi::OsStr>,
    ) -> Self {
        let dirs = ancestors_up_to(project, root);
        let target_env_set = cargo_target_dir.is_some_and(|v| !v.is_empty());
        let lockfile_env_set = cargo_lockfile_path.is_some_and(|v| !v.is_empty());
        let has_target = dirs.iter().any(|d| d.join("target").is_dir());
        let has_lockfile = dirs
            .iter()
            .any(|d| path_entry_exists(&d.join("Cargo.lock")));
        let isolate_target = !target_env_set && !has_target;
        let isolate_lockfile = !lockfile_env_set && !has_lockfile;
        let fallback_lockfiles = if isolate_lockfile {
            dirs.into_iter().map(|d| d.join("Cargo.lock")).collect()
        } else {
            Vec::new()
        };
        Self {
            isolate_target,
            isolate_lockfile,
            fallback_lockfiles,
        }
    }
}

/// Temporary `CARGO_TARGET_DIR` / `CARGO_RESOLVER_LOCKFILE_PATH` environment and RAII fallback cleanup (#616).
pub(crate) struct CargoIsolationGuard {
    pub(crate) _temp_dir: Option<tempfile::TempDir>,
    pub(crate) target_dir: Option<PathBuf>,
    pub(crate) lockfile_path: Option<PathBuf>,
    pub(crate) fallback_lockfiles: Vec<PathBuf>,
}

impl CargoIsolationGuard {
    pub(crate) fn prepare(
        project: &Path,
        root: &Path,
        cargo_target_dir: Option<&std::ffi::OsStr>,
        cargo_lockfile_path: Option<&std::ffi::OsStr>,
    ) -> Result<Self> {
        let plan =
            CargoIsolationPlan::for_root(project, root, cargo_target_dir, cargo_lockfile_path);
        if !plan.isolate_target && !plan.isolate_lockfile {
            return Ok(Self {
                _temp_dir: None,
                target_dir: None,
                lockfile_path: None,
                fallback_lockfiles: Vec::new(),
            });
        }
        let temp_dir = tempfile::Builder::new()
            .prefix("footnote-ra-")
            .tempdir()
            .context("create temp dir for rust-analyzer")?;
        let target_dir = plan.isolate_target.then(|| temp_dir.path().join("target"));
        let lockfile_path = plan
            .isolate_lockfile
            .then(|| temp_dir.path().join("Cargo.lock"));
        Ok(Self {
            _temp_dir: Some(temp_dir),
            target_dir,
            lockfile_path,
            fallback_lockfiles: plan.fallback_lockfiles,
        })
    }

    pub(crate) fn apply(&self, cmd: &mut std::process::Command) {
        if let Some(target_dir) = &self.target_dir {
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        if let Some(lockfile_path) = &self.lockfile_path {
            cmd.env("CARGO_RESOLVER_LOCKFILE_PATH", lockfile_path);
        }
    }
}

impl Drop for CargoIsolationGuard {
    fn drop(&mut self) {
        for path in &self.fallback_lockfiles {
            remove_created_plain_file(path);
        }
    }
}

/// One compiler indexer run in `root`, its SCIP output read back.
pub(crate) fn precise_at(
    project: &Path,
    root: &Path,
    scip_file: &Path,
) -> Result<(&'static str, Vec<scip::Document>)> {
    precise_at_with_cargo_env(
        project,
        root,
        scip_file,
        std::env::var_os("CARGO_TARGET_DIR").as_deref(),
        std::env::var_os("CARGO_RESOLVER_LOCKFILE_PATH").as_deref(),
    )
}

pub(crate) fn precise_at_with_cargo_env(
    project: &Path,
    root: &Path,
    scip_file: &Path,
    cargo_target_dir: Option<&std::ffi::OsStr>,
    cargo_lockfile_path: Option<&std::ffi::OsStr>,
) -> Result<(&'static str, Vec<scip::Document>)> {
    let _scip_cleanup = TempFileGuard::new(scip_file.to_path_buf());
    let ix = indexer(root, scip_file)?;
    // Resolved from PATH here, never by the OS from the project's folder (#272); a missing one is the "not installed" answer.
    let Some(program) = deep::resolve_in_env(ix.program, &[root, project]) else {
        bail!(ix.install);
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(&ix.args).current_dir(root);
    apply_indexer_env(&mut cmd, ix.name);
    let _cargo_isolation = if ix.name == "rust-analyzer scip" {
        let guard =
            CargoIsolationGuard::prepare(project, root, cargo_target_dir, cargo_lockfile_path)?;
        guard.apply(&mut cmd);
        Some(guard)
    } else {
        None
    };
    let out = deep::run_limited(&mut cmd, deep::timeout(), None);
    let out = match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(ix.install),
        r => r.with_context(|| format!("run {}", ix.name))?,
    };
    // rustup's proxy exists but the component is missing: it exits with "Unknown binary 'rust-analyzer'".
    if !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("Unknown binary") {
        bail!(ix.install);
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = if err.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            err.into_owned()
        };
        bail!("{} failed: {}", ix.name, msg.trim());
    }
    // The index is data from another program: refuse a huge one, and a bad one is an error the caller reports (never a panic).
    let bytes = read_index(scip_file, deep::MAX_INDEX_BYTES)
        .with_context(|| format!("{} index {}", ix.name, scip_file.display()))?;
    Ok((ix.name, scip::read(&bytes)?))
}

/// The bytes of a SCIP index, read whole into memory, so refused over `max`. Only a regular file is opened (a FIFO would
/// block the open, `/dev/zero` never ends), a huge one is refused from its size without a read, and the read stops past
/// `max` should the file grow in between. The check and the open are two steps: a FIFO swapped in between would still
/// block the open.
pub(crate) fn read_index(path: &Path, max: u64) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        bail!("an index must be a regular file");
    }
    let size = meta.len();
    if size > max {
        bail!("an index of {size} bytes, over the {max} byte limit");
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    std::fs::File::open(path)?
        .take(max.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        bail!("an index over the {max} byte limit");
    }
    Ok(bytes)
}

/// `write_known` with nothing known: every file is checked and hashed again.
#[cfg(test)]
pub(crate) fn write(
    db: &Path,
    root: &Path,
    docs: &[scip::Document],
    origin: &str,
    compiler: &[bool], // per document: from the compiler's index; the others' links are graded `resolved`
) -> Result<(usize, usize, usize)> {
    write_known(
        db,
        root,
        docs,
        origin,
        compiler,
        &HashMap::new(),
        SymbolIds::default(),
    )
}

/// Module block prefix matching `src/hook/workspace.rs::code_block_depth2`.
pub(crate) fn code_block_depth2(path: &str) -> std::borrow::Cow<'_, str> {
    std::borrow::Cow::Owned(crate::modules::module_block(path, 2))
}

/// `write`, where `known` maps the files the parser has just read (through the same link and root checks) to their hash, so
/// they are not opened again. If `sync_locked` queued a pending sync record for `db`, writes it on the same open connection.
pub(crate) fn write_known(
    db: &Path,
    root: &Path,
    docs: &[scip::Document],
    origin: &str,
    compiler: &[bool],
    known: &HashMap<String, String>,
    previous: SymbolIds,
) -> Result<(usize, usize, usize)> {
    let (counts, mut conn) = write_known_open(db, root, docs, origin, compiler, known, previous)?;
    sync::record_pending_on_conn(db, &mut conn)?;
    drop(conn);
    Ok(counts)
}

/// `write_known`, returning the open write connection on `<building>` so `sync::record_on_conn` reuses its cache and locks.
fn write_known_open(
    db: &Path,
    root: &Path,
    docs: &[scip::Document],
    origin: &str,
    compiler: &[bool],
    known: &HashMap<String, String>,
    mut previous: SymbolIds,
) -> Result<((usize, usize, usize), Connection)> {
    let mut c = Connection::open(db)?;
    // `.building` is disposable and atomically renamed into `db` only after commit, so skip journal/fsync overhead.
    c.execute_batch(
        "PRAGMA synchronous = OFF; PRAGMA journal_mode = OFF; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -64000; PRAGMA locking_mode = EXCLUSIVE;",
    )?;
    let (tables_sql, indexes_sql): (Vec<&str>, Vec<&str>) = SCHEMA
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .partition(|s| !s.starts_with("CREATE INDEX"));
    c.execute_batch(&tables_sql.join(";"))?;
    let tx = c.transaction()?;
    tx.execute(
        "INSERT INTO meta VALUES('root', ?1)",
        [root.to_string_lossy()],
    )?;
    tx.execute("INSERT INTO meta VALUES('origin', ?1)", [origin])?;
    let mut names: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut valid_docs: Vec<(bool, &scip::Document, String, String)> = Vec::new();
    let canon_root = std::fs::canonicalize(root).ok();
    for (di, d) in docs.iter().enumerate() {
        let known = normalize_rel_path(&d.path)
            .ok()
            .and_then(|rel| known.get(&rel).map(|sha| (rel, sha.clone())));
        let Some((rel, sha)) =
            known.or_else(|| validate_scip_doc(root, canon_root.as_deref(), &d.path))
        else {
            continue;
        };
        if !seen_paths.insert(rel.clone()) {
            continue;
        }
        for s in &d.symbols {
            names.insert(&s.symbol, (&s.display_name, &s.signature));
        }
        valid_docs.push((compiler.get(di).copied().unwrap_or(false), d, rel, sha));
    }
    let (mut ids, mut file_ids) = (HashMap::<&str, i64>::new(), Vec::new());
    // Each file in `tests/` is its own crate, and rust-analyzer names its items without the file (`demo 0.1.0 run().`), so
    // two test files with a `fn run` define the same symbol (#197). Each definition is kept, per file, and a reference goes to
    // the one in its own file first.
    let mut own = HashMap::<(usize, &str), i64>::new();
    let mut summary_blocks: HashSet<String> = HashSet::new();
    let mut summary_symbols: usize = 0;
    {
        let mut add_file = tx.prepare("INSERT INTO files(path, sha256) VALUES(?1, ?2)")?;
        let mut add_sym = tx.prepare(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        )?;
        for (di, (_, d, rel, sha)) in valid_docs.iter().enumerate() {
            add_file.execute(params![rel, sha])?;
            let file = tx.last_insert_rowid();
            file_ids.push(file);
            let block = code_block_depth2(rel);
            if !summary_blocks.contains(block.as_ref()) {
                summary_blocks.insert(block.into_owned());
            }
            let file_members = members(d);
            let mut seen_symbols = HashSet::new();
            let definitions: Vec<_> = d
                .occurrences
                .iter()
                .filter(|o| o.roles & scip::DEFINITION != 0 && !o.symbol.starts_with("local "))
                .filter(|o| seen_symbols.insert(o.symbol.as_str()))
                .collect();
            let retained = previous.for_file(rel, sha, &definitions);
            for o in definitions {
                // Already defined in another file: stored again under a name that carries this file.
                let scip = if ids.contains_key(o.symbol.as_str()) {
                    format!("{} @{}", o.symbol, rel)
                } else {
                    o.symbol.clone()
                };
                let (display, signature) =
                    names.get(o.symbol.as_str()).copied().unwrap_or(("", ""));
                let name = if display.is_empty() {
                    short_name(&o.symbol, &file_members)
                } else {
                    display.to_string()
                };
                let sym_kind = if o.roles & scip::TEST != 0 {
                    "test"
                } else {
                    kind(&o.symbol)
                };
                let end = o.enclosing.unwrap_or(o.range)[2];
                let id = match retained.get(o.symbol.as_str()) {
                    Some(&id) => id,
                    None => previous.allocate()?,
                };
                add_sym.execute(params![
                    id,
                    scip,
                    name,
                    sym_kind,
                    signature,
                    file,
                    line_of(o.range[0]),
                    line_of(end)
                ])?;
                if sym_kind != "module" {
                    summary_symbols += 1;
                }
                ids.entry(&o.symbol).or_insert(id);
                own.insert((di, &o.symbol), id);
            }
        }
    }
    let mut refs = 0;
    let ours: std::collections::HashSet<&str> =
        ids.keys().filter_map(|s| package(s).map(|p| p.0)).collect();
    let mut outside: HashMap<(i64, &str, &str), i64> = HashMap::new();
    {
        let mut add = tx.prepare("INSERT INTO refs VALUES(?1, ?2, ?3, ?4, ?5)")?;
        let mut guess = tx.prepare("INSERT INTO guesses VALUES(?1, ?2, ?3, ?4, ?5)")?;
        let mut miss = tx.prepare("INSERT INTO unresolved_calls VALUES(?1, ?2, ?3, ?4, ?5)")?;
        let mut add_list = tx.prepare("INSERT INTO candidate_lists(text) VALUES(?1)")?;
        let mut lists: HashMap<String, i64> = HashMap::new();
        for (i, ((from_base, d, _, _), &file)) in valid_docs.iter().zip(&file_ids).enumerate() {
            let origin = if *from_base { origin } else { "resolved" };
            // Items of this file that can hold a reference (not the module itself), innermost found by the smallest span.
            let items: Vec<(&str, [i32; 4])> = d
                .occurrences
                .iter()
                .filter(|o| {
                    o.roles & scip::DEFINITION != 0
                        && kind(&o.symbol) != "module"
                        && !o.symbol.starts_with("local ")
                })
                .filter_map(|o| o.enclosing.map(|e| (o.symbol.as_str(), e)))
                .collect();
            let span_index = SpanIndex::new(&items);
            let mut ref_occs = Vec::new();
            let mut ref_ranges = Vec::new();
            for o in d
                .occurrences
                .iter()
                .filter(|o| o.roles & scip::DEFINITION == 0)
            {
                let Some(&target) = own
                    .get(&(i, o.symbol.as_str()))
                    .or_else(|| ids.get(o.symbol.as_str()))
                else {
                    // A reference into another package (not a bare path to it): kept as a count for the architecture map.
                    if let Some((pkg, ver)) = package(&o.symbol)
                        .filter(|p| !ours.contains(p.0) && kind(&o.symbol) != "module")
                    {
                        *outside.entry((file, pkg, ver)).or_default() += 1;
                    }
                    continue;
                };
                ref_occs.push((o, target));
                ref_ranges.push(o.range);
            }
            let ref_callers = span_index.resolve_ranges(&ref_ranges);
            for ((o, target), caller_sym) in ref_occs.into_iter().zip(ref_callers) {
                let caller =
                    caller_sym.and_then(|s| own.get(&(i, s)).or_else(|| ids.get(s)).copied());
                // A lower-tier guess: stored apart, so every default query is unchanged by it.
                if o.roles & scip::GUESS != 0 {
                    guess.execute(params![target, file, line_of(o.range[0]), caller, o.rule])?;
                    continue;
                }
                // A call inside macro arguments came from the parser: graded `resolved` even in a compiler file (#197);
                // a dynamic COBOL literal assignment keeps its `propagated_literal` tag (#292).
                let origin = if o.roles & scip::MACRO_ARG != 0 {
                    "resolved"
                } else if o.roles & scip::PROPAGATED_LITERAL != 0 {
                    "propagated_literal"
                } else if o.roles & scip::WRITE_ACCESS != 0 {
                    "write"
                } else if o.roles & scip::READ_ACCESS != 0 {
                    "read"
                } else {
                    origin
                };
                add.execute(params![target, file, line_of(o.range[0]), caller, origin])?;
                refs += 1;
            }
            // Calls the parser could not resolve, each with the item that holds it (by line) and same-named project definitions.
            let unres_lines: Vec<i64> =
                d.unresolved.iter().map(|u| i64::from(u.line) - 1).collect();
            let unres_callers = span_index.resolve_lines(&unres_lines);
            for (u, caller_sym) in d.unresolved.iter().zip(unres_callers) {
                let caller =
                    caller_sym.and_then(|s| own.get(&(i, s)).or_else(|| ids.get(s)).copied());
                let list = match lists.entry(u.candidates.join(",")) {
                    Entry::Occupied(e) => *e.get(),
                    Entry::Vacant(e) => {
                        add_list.execute([e.key()])?;
                        *e.insert(tx.last_insert_rowid())
                    }
                };
                miss.execute(params![file, u.line, caller, u.name, list])?;
            }
        }
    }
    {
        let mut add_out = tx.prepare("INSERT INTO outside VALUES(?1, ?2, ?3, ?4)")?;
        for ((file, pkg, ver), n) in outside {
            add_out.execute(params![file, pkg, ver, n])?;
        }
    }
    if !indexes_sql.is_empty() {
        tx.execute_batch(&indexes_sql.join(";"))?;
    }
    let summary_files = valid_docs.len();
    for (k, v) in [
        (HIGH_WATER_KEY, previous.high_water.to_string()),
        ("summary_version", "1".to_string()),
        ("summary_files", summary_files.to_string()),
        ("summary_blocks", summary_blocks.len().to_string()),
        ("summary_symbols", summary_symbols.to_string()),
    ] {
        tx.execute("INSERT OR REPLACE INTO meta VALUES(?1, ?2)", params![k, v])?;
    }
    tx.commit()?;
    Ok(((valid_docs.len(), ids.len(), refs), c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_duplicate_ids_follow_their_files_when_doc_order_changes() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["a.rs", "b.rs"];
        let mut docs: Vec<_> = files
            .into_iter()
            .map(|path| scip::Document {
                path: path.into(),
                occurrences: vec![scip::Occurrence {
                    symbol: "rust-analyzer cargo demo 0.1.0 shared().".into(),
                    roles: scip::DEFINITION,
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect();
        let known = files
            .into_iter()
            .map(|path| (path.into(), "sha".into()))
            .collect();
        let (_, before) = write_known_open(
            &dir.path().join("before.db"),
            dir.path(),
            &docs,
            "compiler",
            &[true; 2],
            &known,
            SymbolIds::default(),
        )
        .unwrap();
        docs.reverse();
        let (_, after) = write_known_open(
            &dir.path().join("after.db"),
            dir.path(),
            &docs,
            "compiler",
            &[true; 2],
            &known,
            SymbolIds::read(&before).unwrap(),
        )
        .unwrap();
        let stored = |connection: &Connection, path: &str| {
            connection.query_row(
                "SELECT s.id, s.scip FROM symbols s JOIN files f ON f.id = s.file_id WHERE f.path = ?1",
                [path], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            ).unwrap()
        };
        for path in files {
            let (before_id, before_symbol) = stored(&before, path);
            let (after_id, after_symbol) = stored(&after, path);
            assert_ne!(before_symbol, after_symbol, "{path}");
            assert_eq!(before_id, after_id, "{path}");
        }
    }

    #[test]
    fn a_full_rebuild_leaves_nothing_for_vacuum_to_reclaim() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "x\n").unwrap();
        let db = dir.path().join(".footnote.db");
        let _lock = sync::lock(&db).unwrap();
        let snap = sync::Snapshot::take(dir.path());
        let mut store = sync::Store::open(&db, false).unwrap();
        // Distinct lists in scattered key order: their unique index splits into half-empty pages.
        let unresolved = (0..6000_u64)
            .map(|i| scip::Unresolved {
                line: 1,
                name: "f".into(),
                candidates: vec![format!(
                    "src/{:016x}.rs:1",
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                )],
            })
            .collect();
        write_and_replace_locked(BuildWrite {
            root: dir.path(),
            db: &db,
            started: Instant::now(),
            snap: &snap,
            store: &mut store,
            name: "test".into(),
            docs: vec![scip::Document {
                path: "a.rs".into(),
                unresolved,
                ..Default::default()
            }],
            origin: "resolved",
            split: 1,
            upgrade: None,
            report: Vec::new(),
            parsed: None,
            digests: HashMap::new(),
            parser_failed: None,
            reparsed_paths: &HashSet::new(),
        })
        .unwrap();

        let c = rusqlite::Connection::open(&db).unwrap();
        let pages = || -> i64 { c.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap() };
        let built = pages();
        c.execute_batch("VACUUM").unwrap();
        assert_eq!(built, pages(), "the rebuilt graph was not compacted");
    }

    #[test]
    fn write_and_replace_locked_filters_invalid_docs_from_sync_record() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/ok.rs"), "pub fn ok() {}\n").unwrap();
        let db = dir.path().join(".footnote.db");
        let _lock = sync::lock(&db).unwrap();
        let snap = sync::Snapshot::take(dir.path());
        let mut store = sync::Store::open(&db, false).unwrap();
        let mut parsed = ts::index_with(dir.path(), "demo", snap.all.clone(), &mut store).unwrap();
        let mut docs = std::mem::take(&mut parsed.docs);
        docs.push(scip::Document {
            path: "../escape.rs".into(),
            ..Default::default()
        });
        let split = docs.len();
        write_and_replace_locked(BuildWrite {
            root: dir.path(),
            db: &db,
            started: Instant::now(),
            snap: &snap,
            store: &mut store,
            name: "test".into(),
            docs,
            origin: "parser",
            split,
            upgrade: None,
            report: Vec::new(),
            parsed: Some(parsed),
            digests: HashMap::new(),
            parser_failed: None,
            reparsed_paths: &HashSet::new(),
        })
        .unwrap();

        let c = rusqlite::Connection::open(&db).unwrap();
        let doc_paths: Vec<String> = c
            .prepare("SELECT path FROM docs ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(doc_paths, vec!["src/ok.rs"]);
    }

    #[test]
    fn reconcile_precise_upgrade_preserves_cross_file_refs_and_downgrades_gone() {
        let mut fresh_scip = vec![scip::Document {
            path: "src/a.rs".into(),
            symbols: vec![scip::Symbol {
                symbol: "scip_a_fn".into(),
                display_name: "a_fn".into(),
                signature: "fn a_fn()".into(),
            }],
            occurrences: vec![
                scip::Occurrence {
                    range: [0, 0, 0, 4],
                    symbol: "scip_a_fn".into(),
                    roles: scip::DEFINITION,
                    ..Default::default()
                },
                scip::Occurrence {
                    range: [1, 0, 1, 4],
                    symbol: "scip_b_gone".into(),
                    roles: 0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }];
        let stale_scip_docs = vec![scip::Document {
            path: "src/b.rs".into(),
            symbols: vec![scip::Symbol {
                symbol: "scip_b_gone".into(),
                display_name: "old_b".into(),
                signature: "fn old_b()".into(),
            }],
            occurrences: vec![scip::Occurrence {
                range: [0, 0, 0, 4],
                symbol: "scip_b_gone".into(),
                roles: scip::DEFINITION,
                ..Default::default()
            }],
            ..Default::default()
        }];
        let extra = vec![
            scip::Document {
                path: "src/a.rs".into(),
                symbols: vec![scip::Symbol {
                    symbol: "parser_a_fn".into(),
                    display_name: "a_fn".into(),
                    signature: "fn a_fn()".into(),
                }],
                occurrences: vec![scip::Occurrence {
                    range: [0, 0, 0, 4],
                    symbol: "parser_a_fn".into(),
                    roles: scip::DEFINITION,
                    ..Default::default()
                }],
                ..Default::default()
            },
            scip::Document {
                path: "src/b.rs".into(),
                symbols: vec![scip::Symbol {
                    symbol: "parser_b_new".into(),
                    display_name: "new_b".into(),
                    signature: "fn new_b()".into(),
                }],
                occurrences: vec![
                    scip::Occurrence {
                        range: [0, 0, 0, 4],
                        symbol: "parser_b_new".into(),
                        roles: scip::DEFINITION,
                        ..Default::default()
                    },
                    scip::Occurrence {
                        range: [1, 0, 1, 4],
                        symbol: "parser_a_fn".into(),
                        roles: 0,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        ];
        let mut stale_scip = HashSet::from(["src/b.rs".to_string()]);
        let (split, _) = reconcile_precise_upgrade_docs(
            &mut fresh_scip,
            stale_scip_docs,
            extra,
            |_| true,
            &mut stale_scip,
        );
        // `src/a.rs` referenced `scip_b_gone`, so it was downgraded to `stale_scip` (split == 0),
        // while still translating its `parser_a_fn` definition back to `scip_a_fn`.
        assert_eq!(split, 0);
        assert!(stale_scip.contains("src/a.rs"));
        assert_eq!(fresh_scip[0].occurrences[0].symbol, "scip_a_fn");

        // When `src/a.rs` stays fresh (no gone ref), `src/b.rs` translates `parser_a_fn` -> `scip_a_fn`.
        let mut fresh2 = vec![scip::Document {
            path: "src/a.rs".into(),
            symbols: vec![scip::Symbol {
                symbol: "scip_a_fn".into(),
                display_name: "a_fn".into(),
                signature: "fn a_fn()".into(),
            }],
            occurrences: vec![scip::Occurrence {
                range: [0, 0, 0, 4],
                symbol: "scip_a_fn".into(),
                roles: scip::DEFINITION,
                ..Default::default()
            }],
            ..Default::default()
        }];
        let stale2 = vec![scip::Document {
            path: "src/b.rs".into(),
            ..Default::default()
        }];
        let extra2 = vec![
            scip::Document {
                path: "src/a.rs".into(),
                symbols: vec![scip::Symbol {
                    symbol: "parser_a_fn".into(),
                    display_name: "a_fn".into(),
                    signature: "fn a_fn()".into(),
                }],
                occurrences: vec![scip::Occurrence {
                    range: [0, 0, 0, 4],
                    symbol: "parser_a_fn".into(),
                    roles: scip::DEFINITION,
                    ..Default::default()
                }],
                ..Default::default()
            },
            scip::Document {
                path: "src/b.rs".into(),
                occurrences: vec![scip::Occurrence {
                    range: [1, 0, 1, 4],
                    symbol: "parser_a_fn".into(),
                    roles: 0,
                    ..Default::default()
                }],
                ..Default::default()
            },
        ];
        let mut stale_set2 = HashSet::from(["src/b.rs".to_string()]);
        let (split2, _) =
            reconcile_precise_upgrade_docs(&mut fresh2, stale2, extra2, |_| true, &mut stale_set2);
        assert_eq!(split2, 1);
        assert_eq!(fresh2[1].occurrences[0].symbol, "scip_a_fn");
    }
}
