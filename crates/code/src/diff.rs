use super::{
    GuardReason, ImpactCaller, annotated, open_reader, origin, read, stakes, walk_impact_callers,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const GIT_DIFF_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_GIT_DIFF_STDOUT: usize = 16 << 20;

/// Change kind of a file parsed from unified diff output (#85).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatus {
    Modified,
    Added,
    Deleted,
}

impl DiffStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Deleted => "deleted",
        }
    }
}

/// One unified diff hunk header (`@@ -old_start,old_count +new_start,new_count @@`) (#85).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffHunk {
    pub old_start: i64,
    pub old_count: i64,
    pub new_start: i64,
    pub new_count: i64,
}

/// One changed file and its unified diff hunks (#85).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub status: DiffStatus,
    pub hunks: Vec<DiffHunk>,
    pub(crate) hunk_lines: Vec<String>,
}

pub(crate) const MAX_HUNK_LINES_PER_FILE: usize = 512;
pub(crate) const MAX_HUNK_LINE_BYTES: usize = 512;

/// Undo git's C-style quoting of a path (`core.quotePath`), including octal byte escapes. An unquoted path is only
/// trimmed. An escape git does not write keeps the escaped character and drops the backslash.
#[must_use]
pub fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_string();
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let src = inner.as_bytes();
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'\\' && i + 1 < src.len() {
            i += 1;
            match src[i] {
                b'n' => bytes.push(b'\n'),
                b'r' => bytes.push(b'\r'),
                b't' => bytes.push(b'\t'),
                b'\\' => bytes.push(b'\\'),
                b'"' => bytes.push(b'"'),
                b'a' => bytes.push(0x07),
                b'b' => bytes.push(0x08),
                b'f' => bytes.push(0x0c),
                b'v' => bytes.push(0x0b),
                d @ b'0'..=b'7' => {
                    let mut val = u16::from(d - b'0');
                    for _ in 0..2 {
                        if i + 1 < src.len() && (b'0'..=b'7').contains(&src[i + 1]) {
                            i += 1;
                            val = val * 8 + u16::from(src[i] - b'0');
                        } else {
                            break;
                        }
                    }
                    bytes.push(val as u8);
                }
                other => bytes.push(other),
            }
        } else {
            bytes.push(src[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) fn parse_diff_header_path(raw: &str, prefix: &str) -> Option<String> {
    let raw = raw.trim_end_matches('\r');
    // Unquoted GNU/git diffs may carry a trailing tab timestamp; quoted paths keep spaces/tabs inside quotes.
    let raw = if raw.starts_with('"') {
        raw
    } else {
        raw.split('\t').next().unwrap_or(raw)
    };
    if raw == "/dev/null" {
        return None;
    }
    let unquoted = unquote_git_path(raw);
    let stripped = unquoted.strip_prefix(prefix).unwrap_or(&unquoted);
    let norm = stripped.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    (!norm.is_empty()).then(|| norm.to_string())
}

pub(crate) fn parse_hunk_range(spec: &str) -> Option<(i64, i64)> {
    let (start, count) = if let Some((start, count)) = spec.split_once(',') {
        (start.parse::<i64>().ok()?, count.parse::<i64>().ok()?)
    } else {
        (spec.parse::<i64>().ok()?, 1)
    };
    if start < 0 || count < 0 {
        return None;
    }
    if count > 0 {
        start.checked_add(count - 1)?;
    }
    Some((start, count))
}

pub(crate) fn parse_hunk_header(line: &str) -> Option<DiffHunk> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let body = &rest[..end];
    let (old_part, new_part) = body.split_once(' ')?;
    let new_part = new_part.strip_prefix('+')?;
    let (old_start, old_count) = parse_hunk_range(old_part)?;
    let (new_start, new_count) = parse_hunk_range(new_part)?;
    Some(DiffHunk {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

/// Parse `git diff --unified=0` output into deterministically sorted file entries and hunk ranges (#85).
#[must_use]
pub fn parse_unified_diff(diff: &str) -> Vec<DiffFile> {
    let mut by_path: std::collections::BTreeMap<String, DiffFile> =
        std::collections::BTreeMap::new();
    let mut old_path: Option<String> = None;
    let mut new_path: Option<String> = None;
    let mut saw_headers = false;
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut hunk_lines: Vec<String> = Vec::new();

    let flush = |by_path: &mut std::collections::BTreeMap<String, DiffFile>,
                 old_path: &mut Option<String>,
                 new_path: &mut Option<String>,
                 saw_headers: &mut bool,
                 hunks: &mut Vec<DiffHunk>,
                 hunk_lines: &mut Vec<String>| {
        if *saw_headers {
            let resolved = match (old_path.take(), new_path.take()) {
                (None, Some(new)) => Some((new, DiffStatus::Added)),
                (Some(old), None) => Some((old, DiffStatus::Deleted)),
                (Some(_), Some(new)) => Some((new, DiffStatus::Modified)),
                (None, None) => None,
            };
            if let Some((path, status)) = resolved {
                let entry = by_path.entry(path.clone()).or_insert_with(|| DiffFile {
                    path,
                    status,
                    hunks: Vec::new(),
                    hunk_lines: Vec::new(),
                });
                entry.status = status;
                entry.hunks.append(hunks);
                let remaining = MAX_HUNK_LINES_PER_FILE.saturating_sub(entry.hunk_lines.len());
                entry
                    .hunk_lines
                    .extend(hunk_lines.drain(..).take(remaining));
            }
        }
        *old_path = None;
        *new_path = None;
        *saw_headers = false;
        hunks.clear();
        hunk_lines.clear();
    };

    // Lines the current hunk header still owes: they are body, whatever their first characters are (#503).
    let (mut old_left, mut new_left) = (0_i64, 0_i64);

    for line in diff.lines() {
        if old_left > 0 || new_left > 0 {
            let body = if let Some(b) = line.strip_prefix('-').filter(|_| old_left > 0) {
                old_left -= 1;
                Some(b)
            } else if let Some(b) = line.strip_prefix('+').filter(|_| new_left > 0) {
                new_left -= 1;
                Some(b)
            } else if line.starts_with(' ') || line.is_empty() {
                old_left = (old_left - 1).max(0);
                new_left = (new_left - 1).max(0);
                Some("")
            } else if line.starts_with('\\') {
                // "\ No newline at end of file" belongs to the hunk but is not a line.
                continue;
            } else {
                // Counts disagree with the diff: stop trusting them and parse the line as a header.
                old_left = 0;
                new_left = 0;
                None
            };
            if let Some(body) = body {
                if hunk_lines.len() < MAX_HUNK_LINES_PER_FILE {
                    let trimmed = body.trim();
                    if !trimmed.is_empty() {
                        let end =
                            trimmed.floor_char_boundary(MAX_HUNK_LINE_BYTES.min(trimmed.len()));
                        hunk_lines.push(trimmed[..end].to_string());
                    }
                }
                continue;
            }
        }
        if line.starts_with("diff --git ") {
            flush(
                &mut by_path,
                &mut old_path,
                &mut new_path,
                &mut saw_headers,
                &mut hunks,
                &mut hunk_lines,
            );
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            // A non-git unified diff can start directly at `--- ` without a `diff --git ` banner.
            if saw_headers && (new_path.is_some() || !hunks.is_empty()) {
                flush(
                    &mut by_path,
                    &mut old_path,
                    &mut new_path,
                    &mut saw_headers,
                    &mut hunks,
                    &mut hunk_lines,
                );
            }
            old_path = parse_diff_header_path(rest, "a/");
            saw_headers = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            new_path = parse_diff_header_path(rest, "b/");
            saw_headers = true;
            continue;
        }
        if saw_headers && let Some(h) = parse_hunk_header(line) {
            old_left = h.old_count.max(0);
            new_left = h.new_count.max(0);
            hunks.push(h);
        }
    }
    flush(
        &mut by_path,
        &mut old_path,
        &mut new_path,
        &mut saw_headers,
        &mut hunks,
        &mut hunk_lines,
    );
    by_path.into_values().collect()
}

pub(crate) fn hunk_matches_symbol(start: i64, count: i64, line: i64, end_line: i64) -> bool {
    if count > 0 {
        let Some(end) = start.checked_add(count - 1) else {
            return false;
        };
        line <= end && start <= end_line
    } else if count == 0 {
        start > 0 && line <= start && start < end_line
    } else {
        false
    }
}

pub(crate) fn hunk_contained_in_symbol(start: i64, count: i64, line: i64, end_line: i64) -> bool {
    if count > 0 {
        let Some(end) = start.checked_add(count - 1) else {
            return false;
        };
        line <= start && end <= end_line
    } else if count == 0 {
        start > 0 && line <= start && start < end_line
    } else {
        false
    }
}

/// Indexes into `spans` (`(line, end_line)` of a file's definitions) of the definitions a hunk touches: each one it
/// overlaps, except a definition holding a tighter one that contains the whole hunk (#85, #417).
pub(crate) fn hunk_symbol_indexes(spans: &[(i64, i64)], start: i64, count: i64) -> Vec<usize> {
    if count < 0 || (count > 0 && start.checked_add(count - 1).is_none()) {
        return Vec::new();
    }
    let overlapping: Vec<usize> = (0..spans.len())
        .filter(|&i| hunk_matches_symbol(start, count, spans[i].0, spans[i].1))
        .collect();
    let mut contained: Vec<(i64, i64)> = overlapping
        .iter()
        .copied()
        .filter_map(|i| {
            let (line, end) = spans[i];
            hunk_contained_in_symbol(start, count, line, end).then_some((line, end))
        })
        .collect();
    if contained.is_empty() {
        return overlapping;
    }
    // Sort both by `line` descending so a single O(k log k) sweep tracks the tightest `end`
    // among containing symbols strictly to the right (`c.0 > line`) and at the same `line` (`c.0 == line`) (#927).
    contained.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut by_line = overlapping;
    by_line.sort_unstable_by(|&a, &b| spans[b].0.cmp(&spans[a].0));

    let mut min_end_after: Option<i64> = None;
    let mut c_idx = 0usize;
    let mut q_idx = 0usize;
    let mut keep = Vec::with_capacity(by_line.len());
    while q_idx < by_line.len() {
        let cur_line = spans[by_line[q_idx]].0;
        while c_idx < contained.len() && contained[c_idx].0 > cur_line {
            let ce = contained[c_idx].1;
            min_end_after = Some(min_end_after.map_or(ce, |m| m.min(ce)));
            c_idx += 1;
        }
        let min_end_at = if c_idx < contained.len() && contained[c_idx].0 == cur_line {
            let ce = contained[c_idx].1;
            while c_idx < contained.len() && contained[c_idx].0 == cur_line {
                c_idx += 1;
            }
            Some(ce)
        } else {
            None
        };
        while q_idx < by_line.len() && spans[by_line[q_idx]].0 == cur_line {
            let i = by_line[q_idx];
            let end = spans[i].1;
            let shadowed_after = min_end_after.is_some_and(|m| m <= end);
            let shadowed_same = min_end_at.is_some_and(|m| m < end);
            if !shadowed_after && !shadowed_same {
                keep.push(i);
            }
            q_idx += 1;
        }
        if let Some(ce) = min_end_at {
            min_end_after = Some(min_end_after.map_or(ce, |m| m.min(ce)));
        }
    }
    keep.sort_unstable();
    keep
}

pub(crate) fn hunk_display_range(h: DiffHunk, status: DiffStatus) -> [i64; 2] {
    if status == DiffStatus::Deleted || (h.new_count == 0 && h.old_count > 0) {
        let end = if h.old_count > 0 {
            h.old_start.saturating_add(h.old_count - 1)
        } else {
            h.old_start
        };
        [h.old_start, end]
    } else {
        let end = if h.new_count > 0 {
            h.new_start.saturating_add(h.new_count - 1)
        } else {
            h.new_start
        };
        [h.new_start, end]
    }
}

/// Parse `git config --list --name-only -z` output into `filter.<driver>.clean|smudge|process=`
/// overrides. Exit `1` with empty stderr means no matching keys; every other non-zero exit or
/// stderr fails closed.
fn parse_filter_driver_overrides(out: &std::process::Output) -> Result<Vec<String>> {
    if out.status.code() == Some(1) && out.stderr.is_empty() {
        return Ok(Vec::new());
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git config --list failed: {err}");
    }
    let mut seen = std::collections::BTreeSet::new();
    Ok(String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter_map(|name| {
            let (driver, var) = name.strip_prefix("filter.")?.rsplit_once('.')?;
            (!driver.is_empty() && matches!(var, "clean" | "smudge" | "process"))
                .then(|| format!("filter.{driver}.{var}="))
        })
        .filter(|ov| seen.insert(ov.clone()))
        .collect())
}

/// `filter.<driver>.clean|smudge|process=` overrides for every driver the repository or user config
/// defines (#506). `git diff` against the working tree runs `clean` on each changed file, and the command
/// is chosen by the scanned repository's `.git/config`. An empty command makes git skip the filter.
pub(crate) fn filter_driver_overrides(root: &Path) -> Result<Vec<String>> {
    let mut cmd = footnote_core::git_command(root)
        .context("failed to locate git; ensure git is installed and on PATH")?;
    cmd.args(["config", "--list", "--name-only", "-z"]);
    let out = crate::deep::run_limited(&mut cmd, GIT_DIFF_TIMEOUT, Some(MAX_GIT_DIFF_STDOUT))
        .context("failed to run git config --list")?;
    parse_filter_driver_overrides(&out)
}

/// Classify `git rev-parse --verify --quiet HEAD` output: `Ok(true)` when HEAD exists, `Ok(false)` only for a clean
/// unborn-branch exit (`code == 1`, empty stderr), and `Err` for every other failure.
fn check_head_output(out: &std::process::Output) -> Result<bool> {
    if out.status.success() {
        Ok(true)
    } else if out.status.code() == Some(1) && out.stderr.is_empty() {
        Ok(false)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git rev-parse HEAD failed: {err}");
    }
}

/// Parse `git ls-files --others --exclude-standard` output, failing closed on any non-zero exit status.
fn untracked_from_ls_files(out: &std::process::Output) -> Result<Vec<String>> {
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git ls-files failed: {err}");
    }
    let mut untracked = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let p = unquote_git_path(line).replace('\\', "/");
        let p = p.trim_start_matches("./");
        if !p.is_empty() {
            untracked.push(p.to_string());
        }
    }
    untracked.sort();
    untracked.dedup();
    Ok(untracked)
}

/// The read-only `git diff` command for `git_diff`. Submodules are ignored so a submodule's own clean
/// filter never runs (#1113).
fn diff_command(
    root: &Path,
    base: Option<&str>,
    timeout: Duration,
    max_stdout: usize,
) -> Result<std::process::Command> {
    let mut cmd = footnote_core::git_command(root)?;
    for ov in filter_driver_overrides(root)? {
        cmd.args(["-c", &ov]);
    }
    cmd.args([
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.mnemonicPrefix=false",
        "-c",
        "diff.noprefix=false",
        "diff",
        "--unified=0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--relative",
        "--ignore-submodules=all",
        "--no-renames",
    ]);
    if let Some(b) = base {
        cmd.args([b, "--"]);
    } else {
        let mut head_cmd = footnote_core::git_command(root)
            .context("failed to locate git; ensure git is installed and on PATH")?;
        head_cmd.args(["rev-parse", "--verify", "--quiet", "HEAD"]);
        let head = crate::deep::run_limited(&mut head_cmd, timeout, Some(max_stdout))
            .context("failed to run git rev-parse HEAD")?;
        if check_head_output(&head)? {
            cmd.args(["HEAD", "--"]);
        } else {
            cmd.args(["--cached", "--"]);
        }
    }
    Ok(cmd)
}

/// Run read-only `git diff --unified=0` inside `root` against `HEAD` (working tree) or `base`,
/// returning `(unified_diff, untracked_files)` (#85).
pub(crate) fn git_diff(root: &Path, base: Option<&str>) -> Result<(String, Vec<String>)> {
    git_diff_with_limits(root, base, GIT_DIFF_TIMEOUT, MAX_GIT_DIFF_STDOUT)
}

fn git_diff_with_limits(
    root: &Path,
    base: Option<&str>,
    timeout: Duration,
    max_stdout: usize,
) -> Result<(String, Vec<String>)> {
    if !root.is_dir() {
        bail!("{}: project folder does not exist", root.display());
    }
    let mut inside_cmd = footnote_core::git_command(root)
        .context("failed to locate git; ensure git is installed and on PATH")?;
    inside_cmd.args(["rev-parse", "--is-inside-work-tree"]);
    let inside = crate::deep::run_limited(&mut inside_cmd, timeout, Some(max_stdout))
        .context("failed to run git; ensure git is installed and on PATH")?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        bail!(
            "{}: not a git repository; run inside a git checkout or pass a symbol name instead of --diff",
            root.display()
        );
    }
    let base = base.map(str::trim).filter(|s| !s.is_empty());
    if let Some(b) = base {
        check_base_ref(b)?;
    }
    let mut cmd = diff_command(root, base, timeout, max_stdout)?;
    let out = crate::deep::run_limited(&mut cmd, timeout, Some(max_stdout))
        .context("failed to run git diff")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let target = base.unwrap_or("HEAD");
        bail!("git diff failed for {target:?}: {err}");
    }
    let untracked = if base.is_none() {
        let mut u_cmd = footnote_core::git_command(root)
            .context("failed to locate git; ensure git is installed and on PATH")?;
        u_cmd.args([
            "-c",
            "core.quotepath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
        ]);
        let u = crate::deep::run_limited(&mut u_cmd, timeout, Some(max_stdout))
            .context("failed to run git ls-files")?;
        untracked_from_ls_files(&u)?
    } else {
        Vec::new()
    };
    Ok((String::from_utf8_lossy(&out.stdout).into_owned(), untracked))
}

/// A git base ref from the command line: never an option, never control characters.
pub(crate) fn check_base_ref(base: &str) -> Result<&str> {
    if base.starts_with('-') || base.chars().any(char::is_control) {
        bail!("invalid git diff base ref {base:?}");
    }
    Ok(base)
}

/// A read-only copy of one git revision's tree, under a temporary folder that is removed on drop.
pub(crate) struct RevisionCheckout {
    dir: PathBuf,
    audit_root: PathBuf,
}

impl RevisionCheckout {
    /// The folder that the audited root maps to inside the checkout.
    pub(crate) fn path(&self) -> &Path {
        &self.audit_root
    }
}

impl Drop for RevisionCheckout {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Writes the tree of `rev` (a commit, tag or branch) to a temporary folder through a temporary index, so the repository's
/// own index and work tree stay as they are. Filter drivers and symlinks are off, as in `git_diff`.
pub(crate) fn checkout_revision(root: &Path, rev: &str) -> Result<RevisionCheckout> {
    let rev = check_base_ref(rev.trim())?;
    let seq = crate::TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("footnote-rev-{}-{seq}", std::process::id()));
    let tree = dir.join("tree");
    // New and private: never a folder someone else made, and not readable by other users.
    footnote_core::state::create_private_dir_new(&dir)
        .context("failed to create the temporary checkout folder")?;
    std::fs::create_dir(&tree).context("failed to create the temporary checkout folder")?;
    // Built before any git call, so a failure below still removes the folder.
    let mut checkout = RevisionCheckout {
        dir: dir.clone(),
        audit_root: tree.clone(),
    };
    let index = dir.join("index");
    let overrides = filter_driver_overrides(root)?;
    let run = |args: &[&str]| -> Result<String> {
        let mut cmd = footnote_core::git_command(root)
            .context("failed to locate git; ensure git is installed and on PATH")?;
        for ov in &overrides {
            cmd.args(["-c", ov.as_str()]);
        }
        let out = cmd
            .args(["-c", "core.symlinks=false"])
            .env("GIT_INDEX_FILE", &index)
            .args(args)
            .output()
            .context("failed to run git")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("git {} failed for {rev:?}: {err}", args[0]);
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    run(&["read-tree", rev])?;
    let prefix = run(&["rev-parse", "--show-prefix"])?;
    let target = format!("{}/", tree.to_string_lossy().replace('\\', "/"));
    run(&["checkout-index", "-a", "--prefix", &target])?;
    checkout.audit_root = tree.join(prefix.trim());
    Ok(checkout)
}

/// One definition of a changed file.
#[derive(Clone)]
struct IndexedSym {
    id: i64,
    name: String,
    kind: String,
    path: String,
    line: i64,
    end_line: i64,
}

/// Ids or paths bound per `json_each(?1)` lookup.
const LOOKUP_CHUNK: usize = 500;

/// Run `sql` once per [`LOOKUP_CHUNK`] of `keys`, bound as one JSON array, and hand every row to `row`.
fn for_each_chunk<T: serde::Serialize>(
    c: &rusqlite::Connection,
    sql: &str,
    keys: &[T],
    mut row: impl FnMut(&rusqlite::Row) -> rusqlite::Result<()>,
) -> Result<()> {
    let mut stmt = c.prepare(sql)?;
    for chunk in keys.chunks(LOOKUP_CHUNK) {
        let mut rows = stmt.query([serde_json::to_string(chunk)?])?;
        while let Some(r) = rows.next()? {
            row(r)?;
        }
    }
    Ok(())
}

/// Map parsed diff hunks to enclosing symbols in `db` and compute external callers outside the diff set (#85).
pub fn impact_from_diff(
    db: &Path,
    root: Option<&Path>,
    diff_files: &[DiffFile],
    base: Option<&str>,
    untracked_files: &[String],
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let c = open_reader(db)?;

    let mut changed_files_json = Vec::new();
    let mut changed_syms: Vec<IndexedSym> = Vec::new();
    let mut changed_sym_seen: HashSet<i64> = HashSet::new();
    let mut stale: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    let guard = root.map(read::GuardCtx::new);
    let racy_from = guard
        .as_ref()
        .and_then(|_| crate::sync::stamps_racy_from(&c));
    let paths: Vec<String> = diff_files
        .iter()
        .map(|d| d.path.replace('\\', "/"))
        .collect();
    let mut file_rows: HashMap<String, (i64, String)> = HashMap::new();
    for_each_chunk(
        &c,
        "SELECT path, id, sha256 FROM files WHERE path IN (SELECT value FROM json_each(?1))",
        &paths,
        |r| {
            file_rows.insert(r.get(0)?, (r.get(1)?, r.get(2)?));
            Ok(())
        },
    )?;
    let file_ids: Vec<i64> = file_rows.values().map(|row| row.0).collect();
    let mut syms_by_file: HashMap<i64, Vec<IndexedSym>> = HashMap::new();
    for_each_chunk(
        &c,
        "SELECT file_id, id, name, kind, line, end_line
         FROM symbols
         WHERE file_id IN (SELECT value FROM json_each(?1)) AND kind != 'module'
         ORDER BY file_id, line, end_line, name, id",
        &file_ids,
        |r| {
            syms_by_file.entry(r.get(0)?).or_default().push(IndexedSym {
                id: r.get(1)?,
                name: r.get(2)?,
                kind: r.get(3)?,
                path: String::new(),
                line: r.get(4)?,
                end_line: r.get(5)?,
            });
            Ok(())
        },
    )?;
    // A stamp that cannot be read only means the file is hashed again.
    let mut stamps: HashMap<String, (i64, i64, String)> = HashMap::new();
    if racy_from.is_some() {
        for_each_chunk(
            &c,
            "SELECT path, size, mtime, sha256 FROM stamps WHERE path IN (SELECT value FROM json_each(?1))",
            &paths,
            |r| {
                if let (Ok(path), Ok(size), Ok(mtime), Ok(sha)) =
                    (r.get(0), r.get(1), r.get(2), r.get(3))
                {
                    stamps.insert(path, (size, mtime, sha));
                }
                Ok(())
            },
        )?;
    }
    for (df, path) in diff_files.iter().zip(paths.iter().cloned()) {
        let hunks_json: Vec<[i64; 2]> = df
            .hunks
            .iter()
            .map(|h| hunk_display_range(*h, df.status))
            .collect();
        let file_row = file_rows.get(&path);
        let mut file_matched: Vec<IndexedSym> = Vec::new();
        if let Some((file_id, indexed_sha)) = file_row {
            let stamp_fresh = if let (Some(r), Some(racy)) = (root, racy_from)
                && indexed_sha.len() == 64
                && let Some((size, mtime, sha)) = stamps.get(&path)
                && sha == indexed_sha
                && let Ok(m) = std::fs::metadata(r.join(&path))
            {
                let cur_size = i64::try_from(m.len()).unwrap_or(i64::MAX);
                let cur_mtime = crate::ts::mtime_ns(&m);
                cur_size == *size && cur_mtime == *mtime && cur_mtime < racy
            } else {
                false
            };
            let disk = if stamp_fresh {
                None
            } else {
                guard
                    .as_ref()
                    .filter(|_| indexed_sha.len() == 64)
                    .map(|g| g.read(&path))
            };
            let changed = matches!(&disk, Some(Ok(now)) if now.sha256 != *indexed_sha);
            // A deleted file is its diff status's to report. One the guarded read refuses (a link, over the size cap, not
            // text, outside the root) cannot be vouched for: stale, though nothing says its lines moved.
            let unverified = matches!(disk, Some(Err(reason)) if reason != GuardReason::Missing);
            if changed
                || unverified
                || (df.status == DiffStatus::Deleted && indexed_sha.len() == 64)
            {
                stale.insert(path.clone());
            }
            // When the graph was indexed before uncommitted working-tree edits, its line numbers match the old side of the diff.
            let use_old_ranges =
                df.status == DiffStatus::Deleted || (df.status == DiffStatus::Modified && changed);
            let mut syms = syms_by_file.get(file_id).cloned().unwrap_or_default();
            for sym in &mut syms {
                sym.path.clone_from(&path);
            }
            let spans: Vec<(i64, i64)> = syms.iter().map(|s| (s.line, s.end_line)).collect();
            let mut matched_ids: HashSet<i64> = HashSet::new();
            for h in &df.hunks {
                let (start, count) = if use_old_ranges {
                    (h.old_start, h.old_count)
                } else {
                    (h.new_start, h.new_count)
                };
                for i in hunk_symbol_indexes(&spans, start, count) {
                    if matched_ids.insert(syms[i].id) {
                        file_matched.push(syms[i].clone());
                    }
                }
            }
            file_matched.sort_by(|a, b| {
                a.line
                    .cmp(&b.line)
                    .then(a.end_line.cmp(&b.end_line))
                    .then(a.name.cmp(&b.name))
                    .then(a.id.cmp(&b.id))
            });
            for sym in &file_matched {
                if changed_sym_seen.insert(sym.id) {
                    changed_syms.push(sym.clone());
                }
            }
        }
        changed_files_json.push(json!({
            "path": path,
            "status": df.status.as_str(),
            "hunks": hunks_json,
            "symbols": file_matched.iter().map(|s| json!({
                "name": s.name,
                "kind": s.kind,
                "lines": [s.line, s.end_line],
            })).collect::<Vec<_>>(),
        }));
    }

    changed_syms.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.line.cmp(&b.line))
            .then(a.end_line.cmp(&b.end_line))
            .then(a.name.cmp(&b.name))
            .then(a.id.cmp(&b.id))
    });

    // Seed BFS with every symbol in the diff so diff-internal callers are excluded from external blast radius.
    let seeds: Vec<i64> = changed_syms.iter().map(|s| s.id).collect();
    let (callers, graded) = walk_impact_callers(&c, &seeds, depth, limit)?;

    let files: std::collections::BTreeSet<&str> = callers.iter().map(|c| c.path.as_str()).collect();
    let blocks: std::collections::BTreeSet<String> = files
        .iter()
        .map(|f| crate::modules::module_block(f, 2))
        .collect();
    let ext_callers: Vec<Value> = callers
        .iter()
        .filter(|c| !c.is_test)
        .take(limit)
        .map(ImpactCaller::to_json)
        .collect();
    let ext_tests: Vec<Value> = callers
        .iter()
        .filter(|c| c.is_test)
        .take(limit)
        .map(ImpactCaller::to_json)
        .collect();
    let caller_count = callers.iter().filter(|c| !c.is_test).count();
    let test_count = callers.iter().filter(|c| c.is_test).count();
    let max_walk = crate::query::impact_walk_cap(limit);
    let truncated = callers.len() >= max_walk || caller_count > limit || test_count > limit;

    let sym_pkg_by_id: HashMap<i64, String> = changed_syms
        .iter()
        .map(|s| (s.id, stakes::package_root(&s.path)))
        .collect();
    let mut cross_crate_ids: HashSet<i64> = HashSet::new();
    for caller in callers.iter().filter(|c| !c.is_test) {
        let caller_pkg = stakes::package_root(&caller.path);
        for &seed_id in &caller.seed_ids {
            if let Some(sym_pkg) = sym_pkg_by_id.get(&seed_id)
                && caller_pkg != *sym_pkg
            {
                cross_crate_ids.insert(seed_id);
            }
        }
    }
    let changed_symbol_infos: Vec<stakes::ChangedSymbolInfo<'_>> = changed_syms
        .iter()
        .map(|s| stakes::ChangedSymbolInfo {
            name: &s.name,
            path: &s.path,
        })
        .collect();
    let cross_crate_symbols: Vec<stakes::ChangedSymbolInfo<'_>> = changed_syms
        .iter()
        .filter(|s| cross_crate_ids.contains(&s.id))
        .map(|s| stakes::ChangedSymbolInfo {
            name: &s.name,
            path: &s.path,
        })
        .collect();
    let high_stakes_all = stakes::classify_high_stakes(&stakes::StakesInput {
        root,
        diff_files,
        untracked_files,
        changed_symbols: &changed_symbol_infos,
        cross_crate_symbols: &cross_crate_symbols,
    });
    let high_stakes_cap = limit.min(stakes::MAX_HIGH_STAKES_ENTRIES);
    let high_stakes_bounded: Vec<Value> = high_stakes_all
        .iter()
        .take(high_stakes_cap)
        .map(stakes::HighStakesEntry::to_bounded_json)
        .collect();

    Ok(json!({
        "mode": "diff",
        "base": base,
        "depth": depth.max(1),
        "truncated": truncated,
        "origin": origin(&c)?,
        "changed_files": changed_files_json,
        "changed_symbols": changed_syms.iter().map(|s| json!({
            "name": s.name,
            "kind": s.kind,
            "path": s.path,
            "lines": [s.line, s.end_line],
        })).collect::<Vec<_>>(),
        "callers": ext_callers,
        "tests": ext_tests,
        "files": files,
        "blocks": blocks,
        "untracked_files": untracked_files,
        "stale": stale,
        "needs_plan_review": !high_stakes_all.is_empty(),
        "high_stakes": high_stakes_bounded,
        "counts": {
            "changed_files": diff_files.len(),
            "changed_symbols": changed_syms.len(),
            "callers": caller_count,
            "tests": test_count,
            "files": files.len(),
            "compiler_links": graded.0,
            "resolved_links": graded.1,
            "high_stakes": high_stakes_all.len(),
        },
    }))
}

/// Blast-radius of pending git edits (`base = None` for working tree against HEAD, or a git ref/range) (#85).
pub fn impact_diff(
    db: &Path,
    root: &Path,
    base: Option<&str>,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let base = base.map(str::trim).filter(|s| !s.is_empty());
    let (diff_text, untracked) = git_diff(root, base)?;
    let guard = read::GuardCtx::new(root);
    let mut excluded_files = 0usize;
    let diff_files: Vec<DiffFile> = parse_unified_diff(&diff_text)
        .into_iter()
        .filter(|d| {
            let norm = d.path.replace('\\', "/");
            if guard.not_excluded(&norm).is_ok() {
                true
            } else {
                excluded_files += 1;
                false
            }
        })
        .collect();
    let untracked: Vec<String> = untracked
        .into_iter()
        .filter(|p| {
            let norm = p.replace('\\', "/");
            if guard.not_excluded(&norm).is_ok() {
                true
            } else {
                excluded_files += 1;
                false
            }
        })
        .collect();
    let mut out = annotated(
        db,
        impact_from_diff(db, Some(root), &diff_files, base, &untracked, depth, limit),
    )?;
    if let Some(counts) = out.get_mut("counts").and_then(Value::as_object_mut) {
        counts.insert("excluded_files".into(), json!(excluded_files));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_command_ignores_submodules() {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-q"]);
        for base in [None, Some("main")] {
            let cmd =
                diff_command(dir.path(), base, GIT_DIFF_TIMEOUT, MAX_GIT_DIFF_STDOUT).unwrap();
            let args: Vec<_> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(
                args.iter().any(|a| a == "--ignore-submodules=all"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn diff_command_disables_rename_detection() {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-q"]);
        for base in [None, Some("main")] {
            let cmd =
                diff_command(dir.path(), base, GIT_DIFF_TIMEOUT, MAX_GIT_DIFF_STDOUT).unwrap();
            let args: Vec<_> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(args.iter().any(|a| a == "--no-renames"), "{args:?}");
        }
    }

    fn git_ok(root: &Path, args: &[&str]) {
        let out = footnote_core::git_command(root)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Repo with a committed migration, plus an empty index db for `impact_diff`.
    fn rename_repo(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_ok(root, &["init", "-q"]);
        std::fs::create_dir_all(root.join("migrations")).unwrap();
        std::fs::write(root.join("migrations/0042_add.sql"), body).unwrap();
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "init"]);
        let db = root.join("index.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
            [],
        )
        .unwrap();
        (dir, db)
    }

    fn status_of<'a>(out: &'a Value, path: &str) -> Option<&'a str> {
        out["changed_files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == path)
            .and_then(|f| f["status"].as_str())
    }

    #[test]
    fn pure_rename_keeps_both_paths_and_flags_high_stakes() {
        let (dir, db) = rename_repo("ALTER TABLE t ADD COLUMN a INT;\n");
        let root = dir.path();
        git_ok(
            root,
            &["mv", "migrations/0042_add.sql", "migrations/0043_add.sql"],
        );
        let out = impact_diff(&db, root, None, 3, 50).unwrap();
        assert!(
            status_of(&out, "migrations/0042_add.sql").is_some(),
            "{out}"
        );
        assert!(
            status_of(&out, "migrations/0043_add.sql").is_some(),
            "{out}"
        );
        assert_eq!(out["needs_plan_review"], json!(true), "{out}");
    }

    #[test]
    fn partial_rename_reports_old_deleted_and_new_added() {
        let body = "ALTER TABLE t ADD COLUMN a INT;\nALTER TABLE t ADD COLUMN b INT;\n";
        let (dir, db) = rename_repo(body);
        let root = dir.path();
        git_ok(
            root,
            &["mv", "migrations/0042_add.sql", "migrations/0043_add.sql"],
        );
        std::fs::write(
            root.join("migrations/0043_add.sql"),
            format!("{body}ALTER TABLE t ADD COLUMN c INT;\n"),
        )
        .unwrap();
        git_ok(root, &["add", "."]);
        let out = impact_diff(&db, root, None, 3, 50).unwrap();
        assert_eq!(
            status_of(&out, "migrations/0042_add.sql"),
            Some("deleted"),
            "{out}"
        );
        assert!(
            matches!(
                status_of(&out, "migrations/0043_add.sql"),
                Some("added" | "modified")
            ),
            "{out}"
        );
        assert_eq!(out["needs_plan_review"], json!(true), "{out}");
    }

    fn brute_hunk_symbol_indexes(spans: &[(i64, i64)], start: i64, count: i64) -> Vec<usize> {
        let overlapping: Vec<usize> = (0..spans.len())
            .filter(|&i| hunk_matches_symbol(start, count, spans[i].0, spans[i].1))
            .collect();
        overlapping
            .iter()
            .copied()
            .filter(|&i| {
                let (line, end) = spans[i];
                !overlapping.iter().any(|&j| {
                    let (inner_line, inner_end) = spans[j];
                    line <= inner_line
                        && inner_end <= end
                        && (inner_end - inner_line) < (end - line)
                        && hunk_contained_in_symbol(start, count, inner_line, inner_end)
                })
            })
            .collect()
    }

    #[test]
    fn overflowing_hunk_ranges_are_rejected_without_panic_or_wraparound() {
        assert_eq!(parse_hunk_range("9223372036854775807,10"), None);
        assert_eq!(parse_hunk_range("9223372036854775800,10"), None);
        assert_eq!(
            parse_hunk_range("9223372036854775807,1"),
            Some((i64::MAX, 1))
        );
        assert_eq!(
            parse_hunk_range("9223372036854775807,0"),
            Some((i64::MAX, 0))
        );
        assert_eq!(parse_hunk_range("-1,1"), None);
        assert_eq!(parse_hunk_range("1,-1"), None);

        assert_eq!(
            parse_hunk_header("@@ -9223372036854775807,10 +1,1 @@"),
            None
        );
        assert_eq!(
            parse_hunk_header("@@ -1,1 +9223372036854775807,10 @@"),
            None
        );

        let diff = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -9223372036854775807,10 +1,1 @@
-a
+b
";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 1);
        assert!(files[0].hunks.is_empty());

        assert!(!hunk_matches_symbol(i64::MAX, 10, 1, 100));
        assert!(!hunk_matches_symbol(i64::MAX, 10, i64::MAX - 5, i64::MAX));
        assert!(!hunk_contained_in_symbol(i64::MAX, 10, 1, i64::MAX));
        assert!(!hunk_matches_symbol(1, -1, 1, 10));
        assert!(!hunk_contained_in_symbol(1, -1, 1, 10));
        assert!(hunk_symbol_indexes(&[(1, i64::MAX)], i64::MAX, 10).is_empty());

        assert_eq!(
            hunk_display_range(
                DiffHunk {
                    old_start: i64::MAX,
                    old_count: 10,
                    new_start: 1,
                    new_count: 0,
                },
                DiffStatus::Modified,
            ),
            [i64::MAX, i64::MAX]
        );
        assert_eq!(
            hunk_display_range(
                DiffHunk {
                    old_start: 1,
                    old_count: 1,
                    new_start: i64::MAX,
                    new_count: 10,
                },
                DiffStatus::Modified,
            ),
            [i64::MAX, i64::MAX]
        );
        assert_eq!(
            hunk_display_range(
                DiffHunk {
                    old_start: i64::MAX,
                    old_count: 10,
                    new_start: 1,
                    new_count: 1,
                },
                DiffStatus::Deleted,
            ),
            [i64::MAX, i64::MAX]
        );
    }

    #[test]
    fn hunk_symbol_indexes_handles_5000_symbols_and_matches_reference() {
        // 5,000 nested symbols containing a single hunk: only the innermost survives.
        let nested: Vec<(i64, i64)> = (0..5_000).map(|i| (i + 1, 10_000 - i)).collect();
        assert_eq!(hunk_symbol_indexes(&nested, 5_000, 1), vec![4_999]);

        // 5,000 identical spans containing a single hunk: none strictly dominates another.
        let identical = vec![(1_i64, 10_000_i64); 5_000];
        let all: Vec<usize> = (0..5_000).collect();
        assert_eq!(hunk_symbol_indexes(&identical, 5_000, 1), all);

        // Edge-case equivalence against the brute-force reference definition.
        let mixed = vec![
            (1, 50),
            (1, 50),
            (1, 30),
            (5, 25),
            (10, 20),
            (10, 20),
            (12, 18),
            (15, 40),
            (2, 14),
            (16, 17),
        ];
        for (start, count) in [
            (12, 3),
            (12, 7),
            (15, 0),
            (16, 2),
            (10, 11),
            (5, 1),
            (45, 5),
            (1, 50),
        ] {
            assert_eq!(
                hunk_symbol_indexes(&mixed, start, count),
                brute_hunk_symbol_indexes(&mixed, start, count),
                "mismatch for ({start}, {count})"
            );
        }
    }
    #[test]
    fn unquote_git_path_decodes_git_quoting() {
        assert_eq!(unquote_git_path("  src/a b.rs "), "src/a b.rs");
        assert_eq!(unquote_git_path(r#""caf\303\251.rs""#), "café.rs");
        assert_eq!(
            unquote_git_path(r#""\a\b\f\v\t\n\r\"\\""#),
            "\x07\x08\x0c\x0b\t\n\r\"\\"
        );
        assert_eq!(unquote_git_path(r#""a\qb""#), "aqb");
    }

    #[test]
    fn impact_diff_filters_footnoteignored_changed_and_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_ok(root, &["init", "-q"]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::write(root.join(".footnoteignore"), "secrets/\n").unwrap();
        std::fs::write(root.join("src/ok.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(root.join("secrets/key.txt"), "v1\n").unwrap();
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "init"]);

        std::fs::write(root.join("src/ok.rs"), "pub fn ok() { /* edited */ }\n").unwrap();
        std::fs::write(root.join("secrets/key.txt"), "v2\n").unwrap();
        std::fs::write(root.join("secrets/new_secret.txt"), "s3\n").unwrap();

        let db = root.join("index.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
            [],
        )
        .unwrap();

        let out = impact_diff(&db, root, None, 3, 50).unwrap();
        let dumped = serde_json::to_string(&out).unwrap();
        assert!(
            !dumped.contains("secrets/"),
            "ignored path leaked into output: {dumped}"
        );
        assert_eq!(out["counts"]["excluded_files"], json!(2), "{out}");
        assert_eq!(out["counts"]["changed_files"], json!(1), "{out}");
        assert_eq!(status_of(&out, "src/ok.rs"), Some("modified"), "{out}");
    }

    #[test]
    fn git_diff_reports_oversized_stdout_and_unknown_base_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_ok(root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "line1\n").unwrap();
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "init"]);
        std::fs::write(root.join("a.txt"), format!("{}\n", "x".repeat(512))).unwrap();

        let err = git_diff_with_limits(root, None, Duration::from_secs(10), 64).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("64") || msg.contains("exceeded"),
            "expected cap error, got: {msg}"
        );

        let err = git_diff(root, Some("definitely-no-such-ref")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("definitely-no-such-ref"),
            "expected unknown base in error, got: {msg}"
        );
    }

    #[test]
    fn impact_diff_reports_truncated_when_capped_and_false_when_complete() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_ok(root, &["init", "-q"]);
        std::fs::write(root.join("hub.rs"), "pub fn hub() {}\n").unwrap();
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "init"]);
        std::fs::write(root.join("hub.rs"), "pub fn hub() { /* edit */ }\n").unwrap();

        let db = root.join("index.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'hub.rs', 'h1'), (2, 'callers.rs', 'h2')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
             VALUES (1, 's_hub', 'hub', 'function', 'fn hub()', 1, 1, 1)",
            [],
        )
        .unwrap();
        for i in 0..10 {
            let id = i + 2;
            let line = i + 1;
            c.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
                 VALUES (?1, ?2, ?3, 'function', 'fn c()', 2, ?4, ?4)",
                rusqlite::params![id, format!("s_c{i}"), format!("caller_{i}"), line],
            )
            .unwrap();
            c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin)
                 VALUES (1, 2, ?1, ?2, 'compiler')",
                rusqlite::params![line, id],
            )
            .unwrap();
        }

        let capped = impact_diff(&db, root, None, 2, 2).unwrap();
        assert_eq!(capped["truncated"], json!(true), "{capped}");

        let complete = impact_diff(&db, root, None, 2, 20).unwrap();
        assert_eq!(complete["truncated"], json!(false), "{complete}");
    }

    #[test]
    fn head_check_and_ls_files_fail_closed_on_unexpected_errors() {
        let exit_status = |code: i32| {
            let mut cmd = if cfg!(windows) {
                let mut c = std::process::Command::new("cmd");
                c.args(["/C", &format!("exit {code}")]);
                c
            } else {
                let mut c = std::process::Command::new("sh");
                c.args(["-c", &format!("exit {code}")]);
                c
            };
            cmd.status().unwrap()
        };

        let ok = std::process::Output {
            status: exit_status(0),
            stdout: b"abc123\n".to_vec(),
            stderr: Vec::new(),
        };
        assert!(check_head_output(&ok).unwrap());

        let unborn = std::process::Output {
            status: exit_status(1),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        assert!(!check_head_output(&unborn).unwrap());

        let head_err = std::process::Output {
            status: exit_status(128),
            stdout: Vec::new(),
            stderr: b"fatal: corrupt HEAD".to_vec(),
        };
        let msg = format!("{:#}", check_head_output(&head_err).unwrap_err());
        assert!(msg.contains("corrupt HEAD"), "{msg}");

        let head_one_with_stderr = std::process::Output {
            status: exit_status(1),
            stdout: Vec::new(),
            stderr: b"error: bad config".to_vec(),
        };
        assert!(check_head_output(&head_one_with_stderr).is_err());

        let ls_err = std::process::Output {
            status: exit_status(128),
            stdout: Vec::new(),
            stderr: b"fatal: index locked".to_vec(),
        };
        let msg = format!("{:#}", untracked_from_ls_files(&ls_err).unwrap_err());
        assert!(msg.contains("index locked"), "{msg}");

        // Real corrupt repo config must fail instead of falling back to --cached.
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join(".git/config"), "[broken\n").unwrap();
        let err =
            diff_command(dir.path(), None, GIT_DIFF_TIMEOUT, MAX_GIT_DIFF_STDOUT).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("git config --list failed"), "{msg}");
    }

    #[test]
    fn filter_driver_overrides_fails_closed_on_errors() {
        let exit_status = |code: i32| {
            let mut cmd = if cfg!(windows) {
                let mut c = std::process::Command::new("cmd");
                c.args(["/C", &format!("exit {code}")]);
                c
            } else {
                let mut c = std::process::Command::new("sh");
                c.args(["-c", &format!("exit {code}")]);
                c
            };
            cmd.status().unwrap()
        };

        let ok = std::process::Output {
            status: exit_status(0),
            stdout: b"filter.lfs.clean\0filter.lfs.smudge\0filter.lfs.clean\0core.autocrlf\0"
                .to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(
            parse_filter_driver_overrides(&ok).unwrap(),
            vec!["filter.lfs.clean=", "filter.lfs.smudge="]
        );

        let no_keys = std::process::Output {
            status: exit_status(1),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        assert!(parse_filter_driver_overrides(&no_keys).unwrap().is_empty());

        let err_128 = std::process::Output {
            status: exit_status(128),
            stdout: Vec::new(),
            stderr: b"fatal: bad config line".to_vec(),
        };
        let msg = format!("{:#}", parse_filter_driver_overrides(&err_128).unwrap_err());
        assert!(msg.contains("bad config line"), "{msg}");

        let err_1_stderr = std::process::Output {
            status: exit_status(1),
            stdout: Vec::new(),
            stderr: b"error: unable to read config".to_vec(),
        };
        let msg = format!(
            "{:#}",
            parse_filter_driver_overrides(&err_1_stderr).unwrap_err()
        );
        assert!(msg.contains("unable to read config"), "{msg}");
    }
}
