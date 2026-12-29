use super::workspace::{CodeGraphSummary, code_block_depth2, product_enabled};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default suppression duration for `"later"` (7 days in seconds).
pub(crate) const DEFAULT_LATER_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// Hard file-count cap for bounded local indexing preview (#656).
pub(crate) const PREVIEW_MAX_FILES: usize = 50_000;

/// Hard wall-clock time cap for bounded local indexing preview (#656).
pub(crate) const PREVIEW_MAX_DURATION: Duration = Duration::from_millis(1_500);

/// Thresholds above which the launcher asks for an extra confirmation step (#656).
pub(crate) const PREVIEW_LARGE_FILES: usize = 5_000;
pub(crate) const PREVIEW_LARGE_BYTES: u64 = 50 * 1024 * 1024;

const PREVIEW_SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    ".next",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
    ".tox",
    ".mypy_cache",
    ".gradle",
    "bin",
    "obj",
    "coverage",
];

/// Schema version for persisted per-canonical-root indexing offer preferences.
pub(crate) const PREF_SCHEMA_VERSION: u32 = 1;

/// Persisted user decision for a workspace's first-time Code Graph indexing offer (#653, #656).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OfferChoice {
    Later,
    Ignore,
}

/// Per-canonical-root preference stored under `<state>/code/index-offers/<key>.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IndexOfferPref {
    pub(crate) version: u32,
    pub(crate) canonical_root: String,
    pub(crate) choice: OfferChoice,
    pub(crate) updated_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at_unix: Option<u64>,
}

/// Result of probing the local Code Graph without subprocesses, recursive walks, or network.
pub(crate) enum CodeGraphStatus {
    Disabled,
    Present(CodeGraphSummary),
    Empty,
    Inaccessible(String),
    Absent,
}

/// Decision for the SessionStart hook regarding Code Graph indexing offers and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OfferOutcome {
    Silent,
    Diagnostic(String),
    Suggest(String),
}

/// Normalize `root` to an absolute path with `.` / `..` / trailing separators resolved.
pub(crate) fn canonical_root(root: &Path) -> Result<PathBuf> {
    let abs = crate::app::canonical(root)?;
    Ok(abs.components().collect())
}

/// Stable 16-hex key derived from the canonical root path.
#[must_use]
pub(crate) fn root_key(canonical: &Path) -> String {
    let hex = footnote_core::hash(footnote_core::path_hash_key(canonical).as_bytes());
    hex.get(..16).unwrap_or(&hex).to_string()
}

#[cfg(windows)]
fn legacy_root_key(canonical: &Path) -> String {
    let hex = footnote_core::hash(canonical.to_string_lossy().as_bytes());
    hex.get(..16).unwrap_or(&hex).to_string()
}

fn pref_path_for_key(state: &Path, key: &str) -> PathBuf {
    state
        .join("code")
        .join("index-offers")
        .join(format!("{key}.json"))
}

/// Path to the persisted per-canonical-root preference JSON file in `state`.
pub(crate) fn pref_path(state: &Path, root: &Path) -> Result<PathBuf> {
    let canon = canonical_root(root)?;
    Ok(pref_path_for_key(state, &root_key(&canon)))
}

#[cfg(windows)]
fn legacy_pref_path(state: &Path, canon: &Path, primary: &Path) -> Option<PathBuf> {
    let legacy = pref_path_for_key(state, &legacy_root_key(canon));
    (legacy != primary).then_some(legacy)
}

fn read_pref_file(path: &Path) -> Result<Option<IndexOfferPref>> {
    footnote_core::no_links(path)?;
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let pref: IndexOfferPref =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    if pref.version != PREF_SCHEMA_VERSION {
        bail!(
            "unsupported index-offer preference version {}",
            pref.version
        );
    }
    Ok(Some(pref))
}

/// Read the persisted preference for `root`, returning `None` when absent.
pub(crate) fn read_pref(state: &Path, root: &Path) -> Result<Option<IndexOfferPref>> {
    let canon = canonical_root(root)?;
    let path = pref_path_for_key(state, &root_key(&canon));
    if let Some(pref) = read_pref_file(&path)? {
        return Ok(Some(pref));
    }
    #[cfg(windows)]
    if let Some(legacy) = legacy_pref_path(state, &canon, &path) {
        return read_pref_file(&legacy);
    }
    Ok(None)
}

fn write_pref(state: &Path, root: &Path, pref: &IndexOfferPref) -> Result<()> {
    let path = pref_path(state, root)?;
    footnote_core::no_links(&path)?;
    if let Some(parent) = path.parent() {
        footnote_core::state::ensure_private_dir(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(pref)?;
    crate::atomic::write_bytes_atomic(&path, &bytes)
}

/// Suppress indexing offers for `root` until `now_unix + ttl_secs` (7 days by default).
pub(crate) fn set_later(
    state: &Path,
    root: &Path,
    now_unix: u64,
    ttl_secs: Option<u64>,
) -> Result<IndexOfferPref> {
    let canon = canonical_root(root)?;
    let ttl = ttl_secs.unwrap_or(DEFAULT_LATER_TTL_SECS);
    let pref = IndexOfferPref {
        version: PREF_SCHEMA_VERSION,
        canonical_root: canon.to_string_lossy().into_owned(),
        choice: OfferChoice::Later,
        updated_at_unix: now_unix,
        expires_at_unix: Some(now_unix.saturating_add(ttl)),
    };
    write_pref(state, &canon, &pref)?;
    Ok(pref)
}

/// Permanently suppress indexing offers for `root` (revocable via [`revoke_pref`]).
pub(crate) fn set_ignore(state: &Path, root: &Path, now_unix: u64) -> Result<IndexOfferPref> {
    let canon = canonical_root(root)?;
    let pref = IndexOfferPref {
        version: PREF_SCHEMA_VERSION,
        canonical_root: canon.to_string_lossy().into_owned(),
        choice: OfferChoice::Ignore,
        updated_at_unix: now_unix,
        expires_at_unix: None,
    };
    write_pref(state, &canon, &pref)?;
    Ok(pref)
}

fn remove_pref_file(path: &Path) -> Result<bool> {
    footnote_core::no_links(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

/// Remove any persisted indexing offer preference for `root`. Returns `true` if a file was removed.
pub(crate) fn revoke_pref(state: &Path, root: &Path) -> Result<bool> {
    let canon = canonical_root(root)?;
    let path = pref_path_for_key(state, &root_key(&canon));
    let removed = remove_pref_file(&path)?;
    #[cfg(windows)]
    if let Some(legacy) = legacy_pref_path(state, &canon, &path) {
        return Ok(remove_pref_file(&legacy)? || removed);
    }
    Ok(removed)
}

/// Whether `pref` suppresses the indexing offer at `now_unix`.
#[must_use]
pub(crate) fn is_suppressed(pref: &IndexOfferPref, now_unix: u64) -> bool {
    match pref.choice {
        OfferChoice::Ignore => true,
        OfferChoice::Later => pref.expires_at_unix.is_some_and(|exp| now_unix < exp),
    }
}

fn classify_sqlite_error(err: &rusqlite::Error) -> &'static str {
    match err {
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            "locked"
        }
        _ => "corrupt or unreadable",
    }
}

fn normalize_origin(raw: Option<String>) -> String {
    raw.map(|s| s.trim().to_string())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 24
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .unwrap_or_else(|| "compiler".to_string())
}

/// The status of a `db_path` that must not be opened; `None` for a regular file worth opening.
pub(crate) fn code_db_file_status(db_path: &Path) -> Option<CodeGraphStatus> {
    let meta = match std::fs::symlink_metadata(db_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(CodeGraphStatus::Absent),
        Err(e) => {
            return Some(CodeGraphStatus::Inaccessible(format!(
                "inaccessible ({})",
                e.kind()
            )));
        }
    };
    if footnote_core::no_links(db_path).is_err() || !meta.is_file() {
        return Some(CodeGraphStatus::Inaccessible(
            "inaccessible (symlink or non-file)".to_string(),
        ));
    }
    None
}

/// The diagnostic for a graph whose reader failed to open.
pub(crate) fn classify_open_error(err: &anyhow::Error) -> &'static str {
    err.downcast_ref::<rusqlite::Error>()
        .map_or("corrupt or unreadable", classify_sqlite_error)
}

/// Presence only, on an open graph: no summary is computed, so `files` is never scanned. The counts in
/// [`CodeGraphStatus::Present`] are zero; use [`probe_code_graph_status`] when they are needed.
pub(crate) fn probe_code_db_presence_in(c: &rusqlite::Connection) -> CodeGraphStatus {
    use rusqlite::OptionalExtension;

    let row = |sql: &str| c.query_row(sql, [], |_| Ok(())).optional();
    match row("SELECT 1 FROM files LIMIT 1") {
        Ok(None) => CodeGraphStatus::Empty,
        Ok(Some(())) => match row("SELECT 1 FROM symbols LIMIT 1") {
            Ok(_) => CodeGraphStatus::Present(CodeGraphSummary {
                origin: String::new(),
                files: 0,
                blocks: 0,
                symbols: 0,
            }),
            Err(e) => CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
        },
        Err(e) => CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
    }
}

fn probe_single_code_db(db_path: &Path) -> CodeGraphStatus {
    use rusqlite::OptionalExtension;

    if let Some(status) = code_db_file_status(db_path) {
        return status;
    }
    let conn = match rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(e) => return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
    };
    if let Err(e) = conn.busy_timeout(Duration::from_millis(50)) {
        return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string());
    }
    let mut origin_raw: Option<String> = None;
    let mut summary_version: Option<String> = None;
    let mut summary_files: Option<String> = None;
    let mut summary_blocks: Option<String> = None;
    let mut summary_symbols: Option<String> = None;
    match conn.prepare(
        "SELECT key, value FROM meta WHERE key IN ('origin', 'summary_version', 'summary_files', 'summary_blocks', 'summary_symbols')",
    ) {
        Ok(mut meta_stmt) => {
            let mut meta_rows = match meta_stmt.query([]) {
                Ok(r) => r,
                Err(e) => {
                    return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string());
                }
            };
            while let Some(row) = match meta_rows.next() {
                Ok(r) => r,
                Err(e) => {
                    return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string());
                }
            } {
                let Ok(k) = row
                    .get_ref(0)
                    .and_then(|v| v.as_str().map_err(rusqlite::Error::from))
                else {
                    continue;
                };
                let Ok(v) = row
                    .get_ref(1)
                    .and_then(|v| v.as_str().map_err(rusqlite::Error::from))
                else {
                    continue;
                };
                match k {
                    "origin" => origin_raw = Some(v.to_string()),
                    "summary_version" => summary_version = Some(v.to_string()),
                    "summary_files" => summary_files = Some(v.to_string()),
                    "summary_blocks" => summary_blocks = Some(v.to_string()),
                    "summary_symbols" => summary_symbols = Some(v.to_string()),
                    _ => {}
                }
            }
        }
        Err(e) if classify_sqlite_error(&e) == "locked" => {
            return CodeGraphStatus::Inaccessible("locked".to_string());
        }
        Err(_) => {
            // Older/hand-crafted DBs may lack `meta`; fall through to the full scan.
        }
    }
    if summary_version.as_deref() == Some("1")
        && let Some(files) = summary_files
            .as_deref()
            .and_then(|s| s.trim().parse::<usize>().ok())
        && let Some(blocks) = summary_blocks
            .as_deref()
            .and_then(|s| s.trim().parse::<usize>().ok())
        && let Some(symbols) = summary_symbols
            .as_deref()
            .and_then(|s| s.trim().parse::<usize>().ok())
    {
        match conn
            .query_row("SELECT 1 FROM files LIMIT 1", [], |_| Ok(()))
            .optional()
        {
            Ok(None) => return CodeGraphStatus::Empty,
            Ok(Some(())) if files > 0 => {
                return CodeGraphStatus::Present(CodeGraphSummary {
                    origin: normalize_origin(origin_raw),
                    files,
                    blocks,
                    symbols,
                });
            }
            Ok(Some(())) => {
                // Stale cached summary reports 0 files while `files` has rows; fall through to full scan.
            }
            Err(e) => return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
        }
    }
    let mut stmt = match conn.prepare("SELECT path FROM files") {
        Ok(s) => s,
        Err(e) => return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
    };
    let mut rows = match stmt.query([]) {
        Ok(r) => r,
        Err(e) => return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
    };
    let mut files = 0usize;
    let mut blocks = std::collections::HashSet::new();
    while let Some(row) = match rows.next() {
        Ok(r) => r,
        Err(e) => return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
    } {
        let path = match row
            .get_ref(0)
            .and_then(|v| v.as_str().map_err(rusqlite::Error::from))
        {
            Ok(p) => p,
            Err(e) => return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
        };
        files = files.saturating_add(1);
        let block = code_block_depth2(path);
        if !blocks.contains(block.as_ref()) {
            blocks.insert(block.into_owned());
        }
    }
    if files == 0 {
        return CodeGraphStatus::Empty;
    }
    let sym_count = match conn.query_row(
        "SELECT count(*) FROM symbols WHERE kind != 'module'",
        [],
        |r| r.get::<_, i64>(0),
    ) {
        Ok(n) => n,
        Err(e) => return CodeGraphStatus::Inaccessible(classify_sqlite_error(&e).to_string()),
    };
    let symbols = usize::try_from(sym_count).unwrap_or(0);
    CodeGraphStatus::Present(CodeGraphSummary {
        origin: normalize_origin(origin_raw),
        files,
        blocks: blocks.len(),
        symbols,
    })
}

/// Probe the Code Graph across `main_root` and `cwd` without subprocesses or recursive walks.
#[must_use]
pub(crate) fn probe_code_graph_status(
    state: &Path,
    main_root: &Path,
    cwd: &Path,
) -> CodeGraphStatus {
    probe_code_graph_status_with(state, main_root, cwd, probe_single_code_db)
}

/// [`probe_code_graph_status`] with the caller's way of probing one graph file.
pub(crate) fn probe_code_graph_status_with(
    state: &Path,
    main_root: &Path,
    cwd: &Path,
    probe: impl Fn(&Path) -> CodeGraphStatus,
) -> CodeGraphStatus {
    if !product_enabled(state, "code") {
        return CodeGraphStatus::Disabled;
    }
    let mut roots: Vec<&Path> = Vec::with_capacity(2);
    if !main_root.as_os_str().is_empty() && main_root.is_dir() {
        roots.push(main_root);
    }
    if cwd != main_root && !cwd.as_os_str().is_empty() && cwd.is_dir() {
        roots.push(cwd);
    }
    let mut saw_empty = false;
    for root in roots {
        let Ok(db_path) = crate::app::code_db_in(state, root) else {
            continue;
        };
        match probe(&db_path) {
            CodeGraphStatus::Absent => continue,
            CodeGraphStatus::Empty => {
                saw_empty = true;
            }
            other => return other,
        }
    }
    if saw_empty {
        CodeGraphStatus::Empty
    } else {
        CodeGraphStatus::Absent
    }
}

/// Single-level, non-recursive check for at least one real non-hidden entry in `root`.
fn has_workspace_entries(root: &Path) -> bool {
    if root.as_os_str().is_empty() || footnote_core::no_links(root).is_err() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten().take(64) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.starts_with('.') {
            return true;
        }
    }
    false
}

/// Evaluate whether to emit an indexing suggestion, a diagnostic, or stay silent.
#[must_use]
pub(crate) fn evaluate_offer_from_status(
    state: &Path,
    main_root: &Path,
    cwd: &Path,
    status: &CodeGraphStatus,
    session_offered: bool,
    now_unix: u64,
) -> OfferOutcome {
    match status {
        CodeGraphStatus::Disabled | CodeGraphStatus::Present(_) | CodeGraphStatus::Empty => {
            OfferOutcome::Silent
        }
        CodeGraphStatus::Inaccessible(reason) => OfferOutcome::Diagnostic(format!(
            "Footnote: local code index is {reason}; skipping indexing offer. Check permissions or run `footnote doctor` (do not run `footnote code-index` without human confirmation)."
        )),
        CodeGraphStatus::Absent => {
            if session_offered {
                return OfferOutcome::Silent;
            }
            let check_root = if !main_root.as_os_str().is_empty() && main_root.is_dir() {
                main_root
            } else {
                cwd
            };
            if !has_workspace_entries(check_root) {
                return OfferOutcome::Silent;
            }
            match read_pref(state, check_root) {
                Ok(Some(pref)) if is_suppressed(&pref, now_unix) => OfferOutcome::Silent,
                Ok(_) => OfferOutcome::Suggest(
                    "Footnote: this workspace is not yet indexed for code navigation. Ask the user for confirmation before running `footnote code-index` (human confirmation required; never run automatically)."
                        .to_string(),
                ),
                Err(err) => OfferOutcome::Diagnostic(format!(
                    "Footnote: code-index preference file is unreadable ({err}); skipping indexing offer."
                )),
            }
        }
    }
}

/// Bounded local estimation of repository size before running `code-index` (#656).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct IndexPreview {
    pub(crate) canonical_root: String,
    pub(crate) files: usize,
    pub(crate) bytes: u64,
    pub(crate) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) truncated_reason: Option<&'static str>,
    pub(crate) large_repo: bool,
    pub(crate) elapsed_ms: u64,
}

/// Estimate eligible file count and byte volume under `root` within default bounds.
pub(crate) fn preview_index(root: &Path) -> Result<IndexPreview> {
    preview_index_with_limits(root, PREVIEW_MAX_FILES, PREVIEW_MAX_DURATION)
}

/// Bounded walk of `root` honoring ignore rules and refusing symlinks/junctions escaping `root`.
pub(crate) fn preview_index_with_limits(
    root: &Path,
    max_files: usize,
    max_duration: Duration,
) -> Result<IndexPreview> {
    if root.as_os_str().is_empty() {
        bail!("project folder is empty");
    }
    footnote_core::no_links(root)?;
    let canon = canonical_root(root)?;
    if !canon.is_dir() {
        bail!("{} is not a directory", canon.display());
    }

    let started = std::time::Instant::now();
    let mut builder = ignore::WalkBuilder::new(&canon);
    let walk_root = canon.clone();
    builder
        .hidden(false)
        .follow_links(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if footnote_core::is_link(entry.path()) {
                return false;
            }
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            if !is_dir {
                return true;
            }
            // A linked worktree of a repo under the root duplicates it (#1147).
            if footnote_code::is_sibling_linked_worktree(entry.path(), &walk_root) {
                return false;
            }
            let name = entry.file_name().to_string_lossy();
            !(name.starts_with('.') || PREVIEW_SKIP_DIRS.contains(&name.as_ref()))
        });

    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut truncated = false;
    let mut truncated_reason = None;

    for entry in builder.build().flatten() {
        if started.elapsed() >= max_duration {
            truncated = true;
            truncated_reason = Some("time_cap");
            break;
        }
        if entry.depth() == 0 {
            continue;
        }
        if footnote_core::is_link(entry.path()) {
            continue;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if files >= max_files {
            truncated = true;
            truncated_reason = Some("file_cap");
            break;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        files = files.saturating_add(1);
        bytes = bytes.saturating_add(size);
    }

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let large_repo = truncated || files >= PREVIEW_LARGE_FILES || bytes >= PREVIEW_LARGE_BYTES;

    Ok(IndexPreview {
        canonical_root: canon.to_string_lossy().into_owned(),
        files,
        bytes,
        truncated,
        truncated_reason,
        large_repo,
        elapsed_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_summary_db(
        db_path: &Path,
        summary_files: &str,
        summary_blocks: &str,
        summary_symbols: &str,
        file_rows: &[&str],
        symbol_rows: &[(&str, &str)],
    ) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE files (path TEXT PRIMARY KEY);
             CREATE TABLE symbols (name TEXT, kind TEXT);",
        )
        .unwrap();
        for (k, v) in [
            ("origin", "compiler"),
            ("summary_version", "1"),
            ("summary_files", summary_files),
            ("summary_blocks", summary_blocks),
            ("summary_symbols", summary_symbols),
        ] {
            conn.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", [k, v])
                .unwrap();
        }
        for path in file_rows {
            conn.execute("INSERT INTO files (path) VALUES (?1)", [path])
                .unwrap();
        }
        for (name, kind) in symbol_rows {
            conn.execute(
                "INSERT INTO symbols (name, kind) VALUES (?1, ?2)",
                [name, kind],
            )
            .unwrap();
        }
    }

    #[test]
    fn root_key_uses_path_hash_key_normalization() {
        let sample = Path::new("/tmp/ExampleRepo");
        let expected = footnote_core::hash(footnote_core::path_hash_key(sample).as_bytes());
        assert_eq!(root_key(sample), &expected[..16]);

        #[cfg(windows)]
        {
            assert_eq!(
                root_key(Path::new(r"C:\Foo\Bar")),
                root_key(Path::new("c:/foo/bar/"))
            );
            assert_eq!(
                root_key(Path::new(r"C:\Foo\Bar")),
                root_key(Path::new(r"\\?\C:\Foo\Bar"))
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn read_and_revoke_pref_support_legacy_raw_windows_key() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let repo = t.path().join("MixedCaseRepo");
        std::fs::create_dir_all(&repo).unwrap();
        let canon = canonical_root(&repo).unwrap();
        let norm_key = root_key(&canon);
        let legacy_key = legacy_root_key(&canon);
        assert_ne!(norm_key, legacy_key);

        let legacy_path = pref_path_for_key(&state, &legacy_key);
        std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        let pref = IndexOfferPref {
            version: PREF_SCHEMA_VERSION,
            canonical_root: canon.to_string_lossy().into_owned(),
            choice: OfferChoice::Ignore,
            updated_at_unix: 1_700_000_000,
            expires_at_unix: None,
        };
        std::fs::write(&legacy_path, serde_json::to_vec(&pref).unwrap()).unwrap();

        assert_eq!(read_pref(&state, &repo).unwrap(), Some(pref.clone()));
        assert!(revoke_pref(&state, &repo).unwrap());
        assert!(!legacy_path.exists());
        assert!(read_pref(&state, &repo).unwrap().is_none());

        // When both primary and legacy exist, revoke_pref removes both.
        let primary_path = pref_path_for_key(&state, &norm_key);
        std::fs::write(&primary_path, serde_json::to_vec(&pref).unwrap()).unwrap();
        std::fs::write(&legacy_path, serde_json::to_vec(&pref).unwrap()).unwrap();
        assert!(revoke_pref(&state, &repo).unwrap());
        assert!(!primary_path.exists());
        assert!(!legacy_path.exists());
    }

    #[test]
    fn probe_single_code_db_reconciles_summary_with_files_table() {
        let t = tempfile::tempdir().unwrap();

        // Stale summary claims files > 0, but `files` table is empty -> Empty.
        let empty_db = t.path().join("empty.db");
        create_summary_db(&empty_db, "5", "2", "10", &[], &[]);
        assert!(matches!(
            probe_single_code_db(&empty_db),
            CodeGraphStatus::Empty
        ));

        // Stale summary claims 0 files, but `files` table has a row -> falls through to full scan.
        let stale_zero_db = t.path().join("stale_zero.db");
        create_summary_db(
            &stale_zero_db,
            "0",
            "0",
            "0",
            &["src/lib.rs"],
            &[("hi", "function")],
        );
        match probe_single_code_db(&stale_zero_db) {
            CodeGraphStatus::Present(summary) => {
                assert_eq!(summary.files, 1);
                assert_eq!(summary.blocks, 1);
                assert_eq!(summary.symbols, 1);
            }
            _ => panic!("expected Present from full scan fallback"),
        }

        // Consistent summary with existing row returns the cached summary counts.
        let cached_db = t.path().join("cached.db");
        create_summary_db(&cached_db, "3", "2", "7", &["src/lib.rs"], &[]);
        match probe_single_code_db(&cached_db) {
            CodeGraphStatus::Present(summary) => {
                assert_eq!(summary.files, 3);
                assert_eq!(summary.blocks, 2);
                assert_eq!(summary.symbols, 7);
            }
            _ => panic!("expected Present from cached summary"),
        }
    }
}
