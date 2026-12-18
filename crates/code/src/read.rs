//! Lean C1: graph-first code reads, guarded source slicing, outline-first file navigation,
//! and pre-edit read/search telemetry (#46).
//!
//! All live file reads enforce strict path containment (no traversal or absolute paths),
//! reject symlinks and Windows reparse points inside the repository, cap file size, reject
//! binary/non-UTF-8 files, and bound returned source slices by both line count and byte budget.

use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// Maximum live source file size read from disk (4 MiB).
pub const MAX_SOURCE_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Default maximum lines returned for a single symbol body or explicit slice.
pub const DEFAULT_MAX_BODY_LINES: usize = 150;
/// Default maximum UTF-8 bytes returned for a single symbol body or explicit slice.
pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024;
/// Default line count above which an indexed file read returns its outline first.
pub const DEFAULT_OUTLINE_FIRST_LINES: usize = 250;
/// Default maximum symbols listed in a bounded outline response.
pub const DEFAULT_OUTLINE_LIMIT: usize = 150;
/// Default maximum caller call-site snippets attached per `op="symbol"` lookup.
pub const DEFAULT_MAX_CALLER_SNIPPETS: usize = 3;
/// Default number of context lines shown above and below each call site.
pub const DEFAULT_CALLER_CONTEXT_LINES: usize = 2;
/// Default UTF-8 byte budget for all inline caller snippets across one symbol response.
pub const DEFAULT_MAX_CALLER_SNIPPET_BYTES: usize = 2_400;
/// Preview line cap for `BodyMode::Preview` (`targeted: true`).
const PREVIEW_MAX_LINES: usize = 6;
/// Preview character cap for `BodyMode::Preview` (`targeted: true`).
const PREVIEW_MAX_CHARS: usize = 480;
/// Bytes inspected for NUL bytes to detect binary files.
const BINARY_PROBE_BYTES: usize = 8192;

/// How much source code to attach to symbol lookup responses.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyMode {
    /// Signatures, line spans, callers, and callees only.
    None,
    /// Short bounded preview (at most 6 lines / 480 chars) for targeted inspection.
    Preview,
    /// Line- and byte-bounded full definition source slice.
    Full,
}

/// Options controlling graph-first code reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOptions {
    /// Maximum callers/callees per symbol or symbols per outline.
    pub limit: usize,
    /// Source body inclusion mode for symbol lookups.
    pub body: BodyMode,
    /// Maximum lines included in one body or explicit slice.
    pub max_body_lines: usize,
    /// Maximum UTF-8 bytes included in one body or explicit slice.
    pub max_body_bytes: usize,
    /// Line threshold above which an indexed file read returns its outline first.
    pub outline_threshold_lines: usize,
    /// When `true`, whole-file `op="read"` targets outside the code graph return guarded `file_slice`
    /// output instead of `fallback` (still refusing traversal, symlinks, `.git/`, and `.footnoteignore`).
    pub read_unindexed_files: bool,
    /// Override inline caller snippets (`None` = auto when `auto_caller_snippets` and `BodyMode::Full`).
    pub caller_snippets: Option<bool>,
    /// Automatically attach bounded caller snippets on unambiguous `BodyMode::Full` symbol lookups.
    pub auto_caller_snippets: bool,
    /// Maximum caller call sites with inline snippets per symbol entry.
    pub max_caller_snippets: usize,
    /// Context lines before and after each caller call-site line.
    pub caller_context_lines: usize,
    /// Total UTF-8 bytes allowed for all inline caller snippets in one lookup response.
    pub max_caller_snippet_bytes: usize,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            limit: 30,
            body: BodyMode::Full,
            max_body_lines: DEFAULT_MAX_BODY_LINES,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            outline_threshold_lines: DEFAULT_OUTLINE_FIRST_LINES,
            read_unindexed_files: false,
            caller_snippets: None,
            auto_caller_snippets: true,
            max_caller_snippets: DEFAULT_MAX_CALLER_SNIPPETS,
            caller_context_lines: DEFAULT_CALLER_CONTEXT_LINES,
            max_caller_snippet_bytes: DEFAULT_MAX_CALLER_SNIPPET_BYTES,
        }
    }
}

/// Privacy-safe byte and cardinality accounting for one graph-first read call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphReadStats {
    pub op: &'static str,
    pub mode: &'static str,
    /// Whole-file bytes of the indexed file(s) whose full reads were avoided.
    pub baseline_bytes: usize,
    /// Serialized bytes returned by the graph-first response.
    pub returned_bytes: usize,
    pub symbols_returned: usize,
    pub files_touched: usize,
    pub outline_first: bool,
    pub fallback: bool,
}

impl GraphReadStats {
    #[must_use]
    pub fn saved_bytes(&self) -> usize {
        self.baseline_bytes.saturating_sub(self.returned_bytes)
    }

    #[must_use]
    pub fn baseline_tokens_est(&self) -> usize {
        estimate_tokens(self.baseline_bytes)
    }

    #[must_use]
    pub fn returned_tokens_est(&self) -> usize {
        estimate_tokens(self.returned_bytes)
    }
}

/// Standard Footnote token estimator (~4 bytes per token, rounded up for non-zero payloads).
#[must_use]
pub const fn estimate_tokens(bytes: usize) -> usize {
    footnote_core::tokens_est(bytes as u64) as usize
}

/// Reason a live source file read was refused by safety guards.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardReason {
    PathEscape,
    Symlink,
    NotRegularFile,
    FileTooLarge,
    BinaryFile,
    InvalidUtf8,
    Missing,
    IoError,
    /// Under `.git/` or matched by the project's `.footnoteignore`.
    Excluded,
}

impl GuardReason {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::PathEscape => "path_outside_root",
            Self::Symlink => "symlink_refused",
            Self::NotRegularFile => "not_regular_file",
            Self::FileTooLarge => "file_too_large",
            Self::BinaryFile => "binary_file",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::Missing => "file_missing",
            Self::IoError => "io_error",
            Self::Excluded => "path_excluded",
        }
    }

    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::PathEscape => "path escapes repository root or uses disallowed components",
            Self::Symlink => "symlinks and reparse points are not allowed inside the repository",
            Self::NotRegularFile => "target is not a regular file",
            Self::FileTooLarge => "source file exceeds the 4 MiB safety limit",
            Self::BinaryFile => "binary file refused by text source guard",
            Self::InvalidUtf8 => "source file is not valid UTF-8",
            Self::Missing => "source file does not exist on disk",
            Self::IoError => "failed to read source file",
            Self::Excluded => "path is git metadata or excluded by .footnoteignore",
        }
    }
}

/// Validated live UTF-8 source text read from inside a repository root.
#[derive(Debug, Clone)]
pub struct GuardedFile {
    pub rel_path: String,
    pub text: String,
    pub bytes: usize,
    pub sha256: String,
}

impl GuardedFile {
    /// Line count, computed on demand (only outline paths need it).
    #[must_use]
    pub fn total_lines(&self) -> usize {
        self.text.lines().count()
    }
}

/// Bounded source slice extracted from a [`GuardedFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedSlice {
    pub text: String,
    pub start_line: usize,
    pub end_line: usize,
    pub truncated_lines: bool,
    pub truncated_bytes: bool,
    pub cut_at_lines: Option<usize>,
}

/// Parsed intent for a graph-first read target.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadTarget {
    /// Explicit 1-based inclusive line slice of a repo-relative file (`path:start-end` or `path:line`).
    FileSlice {
        path: String,
        start: usize,
        end: usize,
    },
    /// Whole repo-relative file path (answered outline-first when large).
    File(String),
    /// Unqualified, module-qualified (`a::b`), or file-qualified (`src/a.rs::b`) symbol.
    Symbol {
        name: String,
        qualifier: Option<String>,
        file_filter: Option<String>,
    },
}

/// Normalize and validate a repo-relative path, rejecting traversal, drive prefixes, and control chars.
pub fn normalize_rel_path(raw: &str) -> std::result::Result<String, GuardReason> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.chars().any(char::is_control)
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return Err(GuardReason::PathEscape);
    }
    // Reject Windows drive prefixes (e.g., `C:...`) on every platform so DB rows cannot spoof them.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(GuardReason::PathEscape);
    }
    let normalized = trimmed.replace('\\', "/");
    let mut parts = Vec::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or(GuardReason::PathEscape)?;
                if s.is_empty()
                    || s.contains(':')
                    || s.ends_with('.')
                    || s.ends_with(' ')
                    || is_windows_reserved_device_name(s)
                {
                    return Err(GuardReason::PathEscape);
                }
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(GuardReason::PathEscape);
            }
        }
    }
    if parts.is_empty() {
        return Err(GuardReason::PathEscape);
    }
    Ok(parts.join("/"))
}

/// Whether a path segment names a Windows reserved DOS device (case-insensitive, with or without extension).
fn is_windows_reserved_device_name(seg: &str) -> bool {
    let stem = seg.split('.').next().unwrap_or(seg).trim_end_matches(' ');
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// Whether a path segment names git metadata, including Windows spellings that resolve to it
/// (case, trailing dots/spaces, `::$DATA`-style stream suffixes, and the `GIT~1` short name).
fn is_git_segment(seg: &str) -> bool {
    let name = seg.split(':').next().unwrap_or(seg);
    let name = name.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    name == ".git" || name == "git~1"
}

/// A repo-relative path that passed [`GuardCtx::check`], with the metadata the check took (no link was followed).
pub(crate) struct CheckedPath {
    norm: String,
    path: PathBuf,
    pub(crate) meta: fs::Metadata,
}

#[cfg(test)]
thread_local! {
    /// Files [`GuardCtx`] opened on this thread, so tests can prove a file was never read.
    pub(crate) static GUARDED_READS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Per-call guard state: the canonical root and one `.footnoteignore` matcher, built once so a loop over many
/// files pays the ignore-file parse and the root canonicalization once instead of per file.
pub(crate) struct GuardCtx<'a> {
    root: &'a Path,
    canon_root: Option<PathBuf>,
    ig: ignore::gitignore::Gitignore,
}

impl<'a> GuardCtx<'a> {
    pub(crate) fn new(root: &'a Path) -> Self {
        Self {
            root,
            canon_root: fs::canonicalize(root).ok(),
            ig: crate::ts::load_footnote_ignore(root),
        }
    }

    /// Refuse a normalized repo-relative path that has a `.git` segment or matches `.footnoteignore`.
    pub(crate) fn not_excluded(&self, norm: &str) -> std::result::Result<(), GuardReason> {
        if norm.split('/').any(is_git_segment) {
            return Err(GuardReason::Excluded);
        }
        if self.ig.matched_path_or_any_parents(norm, false).is_ignore() {
            return Err(GuardReason::Excluded);
        }
        Ok(())
    }

    /// Same check against the canonical (on-disk spelling) path, so `.ENV` cannot dodge a `.env` rule on a
    /// case-insensitive filesystem. Paths outside the canonical root are left to the caller.
    pub(crate) fn canonical_not_excluded(
        &self,
        canon_root: &Path,
        canon: &Path,
    ) -> std::result::Result<(), GuardReason> {
        let Ok(rel) = canon.strip_prefix(canon_root) else {
            return Ok(());
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if rel.is_empty() {
            return Ok(());
        }
        self.not_excluded(&rel)
    }

    /// Safely read a live UTF-8 source file under the root; see [`safe_read_source`].
    pub(crate) fn read(&self, rel_path: &str) -> std::result::Result<GuardedFile, GuardReason> {
        Self::read_checked(self.check(rel_path)?)
    }

    /// The path guards of [`Self::read`] (exclusion, links, file type, root escape) without opening the file or
    /// enforcing the source-file byte cap (used for `.env` presence checks).
    pub(crate) fn check_regular(
        &self,
        rel_path: &str,
    ) -> std::result::Result<CheckedPath, GuardReason> {
        let root = self.root;
        let norm = normalize_rel_path(rel_path)?;
        self.not_excluded(&norm)?;
        let canon_root = self.canon_root.as_deref().ok_or(GuardReason::IoError)?;
        let mut current = root.to_path_buf();
        let mut last_meta = None;
        for seg in norm.split('/') {
            current.push(seg);
            let meta = match fs::symlink_metadata(&current) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(GuardReason::Missing);
                }
                Err(_) => return Err(GuardReason::IoError),
            };
            if footnote_core::is_link(&current) || meta.file_type().is_symlink() {
                return Err(GuardReason::Symlink);
            }
            last_meta = Some(meta);
        }
        let meta = last_meta.ok_or(GuardReason::Missing)?;
        if !meta.is_file() {
            return Err(GuardReason::NotRegularFile);
        }
        let canon_file = fs::canonicalize(&current).map_err(|_| GuardReason::IoError)?;
        if !canon_file.starts_with(canon_root) {
            return Err(GuardReason::PathEscape);
        }
        self.canonical_not_excluded(canon_root, &canon_file)?;
        Ok(CheckedPath {
            norm,
            path: current,
            meta,
        })
    }

    /// The path guards of [`Self::read`] (exclusion, links, file type, size cap, root escape) without opening the file.
    pub(crate) fn check(&self, rel_path: &str) -> std::result::Result<CheckedPath, GuardReason> {
        let checked = self.check_regular(rel_path)?;
        if checked.meta.len() > MAX_SOURCE_FILE_BYTES {
            return Err(GuardReason::FileTooLarge);
        }
        Ok(checked)
    }

    /// Read a file whose path passed [`Self::check`]: the content guards (size, binary, UTF-8) and its hash.
    fn read_checked(checked: CheckedPath) -> std::result::Result<GuardedFile, GuardReason> {
        let CheckedPath {
            norm,
            path: current,
            meta,
        } = checked;
        #[cfg(test)]
        GUARDED_READS.with_borrow_mut(|reads| reads.push(norm.clone()));
        let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
        File::open(&current)
            .map_err(|_| GuardReason::IoError)?
            .take(MAX_SOURCE_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|_| GuardReason::IoError)?;
        if buf.len() as u64 > MAX_SOURCE_FILE_BYTES {
            return Err(GuardReason::FileTooLarge);
        }
        let probe = &buf[..buf.len().min(BINARY_PROBE_BYTES)];
        if probe.contains(&0) {
            return Err(GuardReason::BinaryFile);
        }
        let sha256 = footnote_core::hash(&buf);
        let bytes = buf.len();
        let text = String::from_utf8(buf).map_err(|_| GuardReason::InvalidUtf8)?;
        Ok(GuardedFile {
            rel_path: norm,
            text,
            bytes,
            sha256,
        })
    }
}

/// [`GuardCtx::not_excluded`] for one path (builds a matcher; loops should hold a [`GuardCtx`]).
pub(crate) fn guard_not_excluded(root: &Path, norm: &str) -> std::result::Result<(), GuardReason> {
    GuardCtx::new(root).not_excluded(norm)
}

/// [`GuardCtx::canonical_not_excluded`] for one path.
pub(crate) fn guard_canonical_not_excluded(
    root: &Path,
    canon_root: &Path,
    canon: &Path,
) -> std::result::Result<(), GuardReason> {
    GuardCtx::new(root).canonical_not_excluded(canon_root, canon)
}

/// Safely read a live UTF-8 source file under `root` with traversal, symlink/reparse-point,
/// exclusion (`.git/`, `.footnoteignore`), file-type, size, and binary guards.
pub fn safe_read_source(
    root: &Path,
    rel_path: &str,
) -> std::result::Result<GuardedFile, GuardReason> {
    GuardCtx::new(root).read(rel_path)
}

/// Extract a 1-based inclusive line slice bounded by both `max_lines` and `max_bytes`.
#[must_use]
pub fn slice_guarded_text(
    text: &str,
    start_line: usize,
    end_line: usize,
    max_lines: usize,
    max_bytes: usize,
) -> BoundedSlice {
    if start_line == 0 || end_line < start_line || max_lines == 0 || max_bytes == 0 {
        return BoundedSlice {
            text: String::new(),
            start_line,
            end_line: start_line.saturating_sub(1),
            truncated_lines: false,
            truncated_bytes: false,
            cut_at_lines: None,
        };
    }
    let requested = end_line - start_line + 1;
    let mut out = String::new();
    let mut emitted = 0usize;
    let mut truncated_lines = false;
    let mut truncated_bytes = false;
    let mut iter = text.lines().skip(start_line - 1).take(requested);

    for line in iter.by_ref() {
        if emitted >= max_lines {
            truncated_lines = true;
            break;
        }
        let sep = usize::from(emitted > 0);
        let needed = sep + line.len();
        if out.len() + needed > max_bytes {
            let avail = max_bytes.saturating_sub(out.len() + sep);
            let cut = line.floor_char_boundary(avail);
            if cut > 0 {
                if sep == 1 {
                    out.push('\n');
                }
                out.push_str(&line[..cut]);
                emitted += 1;
            }
            truncated_bytes = true;
            break;
        }
        if sep == 1 {
            out.push('\n');
        }
        out.push_str(line);
        emitted += 1;
    }

    if !truncated_lines && !truncated_bytes && emitted == max_lines && iter.next().is_some() {
        truncated_lines = true;
    }

    let actual_end = if emitted == 0 {
        start_line.saturating_sub(1)
    } else {
        start_line + emitted - 1
    };

    BoundedSlice {
        text: out,
        start_line,
        end_line: actual_end,
        truncated_lines,
        truncated_bytes,
        cut_at_lines: truncated_lines.then_some(max_lines),
    }
}

/// An ASCII identifier: a letter or `_`, then letters, digits or `_`.
#[must_use]
pub(crate) fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn has_known_file_ext(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "go"
            | "java"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "toml"
            | "json"
            | "yaml"
            | "yml"
            | "md"
            | "txt"
            | "sql"
            | "sh"
            | "ps1"
            | "cfg"
            | "ini"
            | "log"
            | "csv"
            | "xml"
            | "html"
            | "css"
    )
}

fn looks_like_file_path(s: &str) -> bool {
    s.contains('/') || s.contains('\\') || has_known_file_ext(s)
}

/// A line `12` or a line range `12-40` as `(start, end)`: 1-based, `end >= start`.
#[must_use]
pub(crate) fn parse_line_range(spec: &str) -> Option<(usize, usize)> {
    if let Some((a, b)) = spec.split_once('-') {
        let start: usize = a.parse().ok()?;
        let end: usize = b.parse().ok()?;
        (start > 0 && end >= start).then_some((start, end))
    } else {
        let line: usize = spec.parse().ok()?;
        (line > 0).then_some((line, line))
    }
}

/// Parse a target string into a file slice, whole file path, or (optionally qualified) symbol.
#[must_use]
pub fn parse_read_target(raw: &str, db: Option<&Connection>) -> ReadTarget {
    let trimmed = raw.trim();

    // 1. Explicit file slice: `path:start-end` or `path:line`.
    if let Some((lhs, rhs)) = trimmed.rsplit_once(':')
        && !lhs.is_empty()
        && !lhs.ends_with(':')
        && let Some((start, end)) = parse_line_range(rhs)
        && looks_like_file_path(lhs)
    {
        return ReadTarget::FileSlice {
            path: lhs.replace('\\', "/").trim_start_matches("./").to_string(),
            start,
            end,
        };
    }

    // 2. File-qualified symbol: `path/to/file.rs::symbol` or `path/to/file.rs:symbol`.
    if let Some((lhs, rhs)) = trimmed
        .rsplit_once("::")
        .or_else(|| trimmed.rsplit_once(':'))
        && looks_like_file_path(lhs)
        && is_ident(rhs)
    {
        let file = lhs.replace('\\', "/").trim_start_matches("./").to_string();
        return ReadTarget::Symbol {
            name: rhs.to_string(),
            qualifier: None,
            file_filter: Some(file),
        };
    }

    // 3. Exact indexed file path in the database, or explicit file path syntax.
    let norm = trimmed
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    let indexed_file = db.is_some_and(|c| {
        c.query_row(
            "SELECT 1 FROM files WHERE path = ?1 LIMIT 1",
            [&norm],
            |_| Ok(true),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(false)
    });
    if indexed_file || looks_like_file_path(trimmed) {
        return ReadTarget::File(norm);
    }

    // 4. Module/type-qualified or bare symbol (`a::b`, `a.b`, `sym`).
    parse_symbol_query(trimmed)
}

/// Parse a symbol query string (`sym`, `mod::sym`, `file.rs::sym`, `mod.sym`).
#[must_use]
pub fn parse_symbol_query(raw: &str) -> ReadTarget {
    let trimmed = raw.trim();
    if let Some((lhs, rhs)) = trimmed
        .rsplit_once("::")
        .or_else(|| trimmed.rsplit_once(':'))
        && looks_like_file_path(lhs)
        && is_ident(rhs)
    {
        return ReadTarget::Symbol {
            name: rhs.to_string(),
            qualifier: None,
            file_filter: Some(lhs.replace('\\', "/").trim_start_matches("./").to_string()),
        };
    }
    if let Some((qual, name)) = trimmed.rsplit_once("::")
        && !qual.is_empty()
        && !name.is_empty()
    {
        return ReadTarget::Symbol {
            name: name.to_string(),
            qualifier: Some(qual.to_string()),
            file_filter: None,
        };
    }
    if let Some((qual, name)) = trimmed.rsplit_once('.')
        && !qual.is_empty()
        && is_ident(name)
        && !has_known_file_ext(trimmed)
    {
        return ReadTarget::Symbol {
            name: name.to_string(),
            qualifier: Some(qual.to_string()),
            file_filter: None,
        };
    }
    ReadTarget::Symbol {
        name: trimmed.to_string(),
        qualifier: None,
        file_filter: None,
    }
}

fn qualifier_matches(qualifier: &str, path: &str, signature: &str, scip: &str) -> bool {
    let hay = format!(
        "{} {} {}",
        path.replace('\\', "/"),
        signature,
        scip.replace('\\', "/")
    )
    .to_ascii_lowercase();
    let ql = qualifier.to_ascii_lowercase();
    if hay.contains(&ql) {
        return true;
    }
    let parts: Vec<&str> = ql
        .split("::")
        .flat_map(|p| p.split('.'))
        .filter(|p| !p.is_empty())
        .collect();
    !parts.is_empty() && parts.iter().all(|part| hay.contains(part))
}

fn is_markdown_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

/// Parses ATX headings (`#`..`######`) outside fenced code blocks into
/// `(start_line, end_line, title, level)` tuples (1-based inclusive line numbers).
fn parse_markdown_headings(lines: &[&str]) -> Vec<(usize, usize, String, usize)> {
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut raw: Vec<(usize, String, usize)> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some(first) = trimmed.chars().next()
            && (first == '`' || first == '~')
        {
            let run_len = trimmed.bytes().take_while(|&b| b == first as u8).count();
            if run_len >= 3 {
                if !in_fence {
                    in_fence = true;
                    fence_char = first;
                    fence_len = run_len;
                } else if first == fence_char
                    && run_len >= fence_len
                    && trimmed[run_len..].trim().is_empty()
                {
                    in_fence = false;
                }
                continue;
            }
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let title = rest.trim().trim_end_matches('#').trim();
                if !title.is_empty() {
                    raw.push((idx + 1, title.to_string(), hashes));
                }
            }
        }
    }

    let total_lines = lines.len().max(1);
    let mut out = Vec::with_capacity(raw.len());
    for i in 0..raw.len() {
        let (start, ref title, level) = raw[i];
        let mut end = total_lines;
        for &(next_start, _, next_level) in &raw[i + 1..] {
            if next_level <= level {
                end = next_start.saturating_sub(1).max(start);
                break;
            }
        }
        out.push((start, end, title.clone(), level));
    }
    out
}

/// Format compact markdown heading outline lines (`start-end hN title`), returning `(lines, total_headings)`.
fn compact_markdown_outline(text: &str, cap: usize) -> (Vec<String>, usize) {
    let line_refs: Vec<&str> = text.lines().collect();
    let headings = parse_markdown_headings(&line_refs);
    let total = headings.len();
    let lines = headings
        .into_iter()
        .take(cap)
        .map(|(start, end, name, level)| format!("{start}-{end} h{level} {name}"))
        .collect();
    (lines, total)
}

/// Look up `(file_id, sha256)` for a normalized repository-relative path.
fn lookup_file_row(c: &Connection, norm: &str) -> Result<Option<(i64, String)>> {
    c.query_row(
        "SELECT id, sha256 FROM files WHERE path = ?1",
        [norm],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

/// Build a bounded file/slice payload from a [`GuardedFile`] and [`GuardedSlice`].
fn build_slice_payload(
    mode: &str,
    indexed: bool,
    norm: &str,
    total_lines: usize,
    file_bytes: usize,
    sliced: &BoundedSlice,
) -> Value {
    let mut payload = json!({
        "mode": mode,
        "indexed": indexed,
        "path": norm,
        "lines": [sliced.start_line, sliced.end_line],
        "total_lines": total_lines,
        "file_bytes": file_bytes,
        "body": sliced.text,
    });
    if let Some(cut) = sliced.cut_at_lines {
        payload["body_cut_at"] = json!(cut);
    }
    if sliced.truncated_bytes {
        payload["body_truncated_bytes"] = json!(true);
    }
    payload
}

/// Returns `(start_line, end_line, heading_name)` spans for a Markdown file, if readable and non-empty.
pub fn markdown_outline_lines(
    root: &Path,
    norm: &str,
    max_entries: usize,
) -> Option<Vec<(usize, usize, String)>> {
    if !is_markdown_path(norm) {
        return None;
    }
    let file = safe_read_source(root, norm).ok()?;
    let line_refs: Vec<&str> = file.text.lines().collect();
    let headings = parse_markdown_headings(&line_refs);
    if headings.is_empty() {
        return None;
    }
    Some(
        headings
            .into_iter()
            .take(max_entries.max(1))
            .map(|(s, e, name, _)| (s, e, name))
            .collect(),
    )
}

/// Bounded file outline on an already-open graph reader, with the graph's `graph` block (#415, #597).
pub fn outline_bounded_in(
    c: &Connection,
    db: &Path,
    root: &Path,
    path: &str,
    limit: usize,
) -> Result<(Value, GraphReadStats)> {
    let (mut v, stats) = outline_bounded_inner_in(c, root, path, limit)?;
    crate::sync::annotate(db, &mut v);
    Ok((v, stats))
}

/// Bounded file outline (see `outline_bounded_in`), opening a fresh read-only connection.
pub fn outline_bounded(
    db: &Path,
    root: &Path,
    path: &str,
    limit: usize,
) -> Result<(Value, GraphReadStats)> {
    let c = crate::open_reader(db)?;
    outline_bounded_in(&c, db, root, path, limit)
}

/// Compact outline data for one file returned by [`outline_batch_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineBatchEntry {
    pub target: String,
    pub lines: Vec<String>,
    pub total_symbols: usize,
}

/// Extract compact outline lines across multiple files on an already-open read-only connection (#597).
pub fn outline_batch_entries_in(
    c: &Connection,
    root: &Path,
    paths: &[String],
    limit: usize,
) -> Result<(Vec<OutlineBatchEntry>, GraphReadStats)> {
    let cap_usize = limit.max(1);
    let guard = LazyCell::new(|| GuardCtx::new(root));
    let cap = i64::try_from(cap_usize).unwrap_or(i64::MAX);
    let normed: Vec<String> = paths
        .iter()
        .map(|raw| normalize_rel_path(raw).map_err(|r| anyhow::anyhow!("{}", r.message())))
        .collect::<Result<_>>()?;

    let mut file_ids: std::collections::HashMap<String, i64> =
        std::collections::HashMap::with_capacity(normed.len());
    {
        let mut stmt_files = c.prepare_cached(
            "SELECT path, id FROM files WHERE path IN (SELECT value FROM json_each(?1))",
        )?;
        for chunk in normed.chunks(500) {
            let json = serde_json::to_string(chunk)?;
            let mut rows = stmt_files.query([json])?;
            while let Some(r) = rows.next()? {
                file_ids.insert(r.get(0)?, r.get(1)?);
            }
        }
    }

    let mut unique_ids: Vec<i64> = file_ids.values().copied().collect();
    unique_ids.sort_unstable();
    unique_ids.dedup();

    let mut counts: std::collections::HashMap<i64, usize> =
        std::collections::HashMap::with_capacity(unique_ids.len());
    let mut syms_by_file: std::collections::HashMap<i64, Vec<String>> =
        std::collections::HashMap::with_capacity(unique_ids.len());
    if !unique_ids.is_empty() {
        let mut stmt_counts = c.prepare_cached(
            "SELECT file_id, count(*) FROM symbols \
             WHERE file_id IN (SELECT value FROM json_each(?1)) \
               AND kind != 'module' AND kind != 'other' AND trim(name) != '' \
             GROUP BY file_id",
        )?;
        let mut stmt_syms = c.prepare_cached(
            "SELECT file_id, name, kind, line, end_line FROM ( \
               SELECT file_id, name, kind, line, end_line, \
                      row_number() OVER (PARTITION BY file_id ORDER BY line) AS rn \
               FROM symbols \
               WHERE file_id IN (SELECT value FROM json_each(?1)) \
                 AND kind != 'module' AND kind != 'other' AND trim(name) != '' \
             ) WHERE rn <= ?2 ORDER BY file_id, line",
        )?;
        for chunk in unique_ids.chunks(500) {
            let json = serde_json::to_string(chunk)?;
            let mut rows = stmt_counts.query([&json])?;
            while let Some(r) = rows.next()? {
                let fid: i64 = r.get(0)?;
                let cnt: i64 = r.get(1)?;
                counts.insert(fid, usize::try_from(cnt).unwrap_or(0));
            }
            let mut rows = stmt_syms.query(params![&json, cap])?;
            while let Some(r) = rows.next()? {
                let fid: i64 = r.get(0)?;
                let name: String = r.get(1)?;
                let kind: String = r.get(2)?;
                let start: i64 = r.get(3)?;
                let end: i64 = r.get(4)?;
                syms_by_file
                    .entry(fid)
                    .or_default()
                    .push(format!("{start}-{end} {kind} {}", name.trim()));
            }
        }
    }

    let mut entries = Vec::with_capacity(paths.len());
    let mut baseline_bytes = 0usize;
    let mut returned_bytes = 0usize;
    let mut symbols_returned = 0usize;
    let mut files_touched = 0usize;
    let mut any_fallback = false;

    for (raw_target, norm) in paths.iter().zip(normed.iter()) {
        if let Some(&file_id) = file_ids.get(norm) {
            let total_symbols = counts.get(&file_id).copied().unwrap_or(0);
            let lines = syms_by_file.get(&file_id).cloned().unwrap_or_default();
            for line in &lines {
                returned_bytes += line.len() + 1;
            }
            let file_bytes = std::fs::symlink_metadata(root.join(norm))
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map_or(0usize, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
            baseline_bytes = baseline_bytes.saturating_add(file_bytes);
            if file_bytes > 0 {
                files_touched += 1;
            }
            symbols_returned += lines.len();
            entries.push(OutlineBatchEntry {
                target: raw_target.clone(),
                lines,
                total_symbols,
            });
        } else if is_markdown_path(norm)
            && let Ok(file) = guard.read(norm)
        {
            let (lines, total_symbols) = compact_markdown_outline(&file.text, cap_usize);
            for line in &lines {
                returned_bytes += line.len() + 1;
            }
            baseline_bytes = baseline_bytes.saturating_add(file.bytes);
            if file.bytes > 0 {
                files_touched += 1;
            }
            symbols_returned += lines.len();
            entries.push(OutlineBatchEntry {
                target: raw_target.clone(),
                lines,
                total_symbols,
            });
        } else {
            any_fallback = true;
            entries.push(OutlineBatchEntry {
                target: raw_target.clone(),
                lines: Vec::new(),
                total_symbols: 0,
            });
        }
    }

    Ok((
        entries,
        GraphReadStats {
            op: "outline",
            mode: "batch_outline",
            baseline_bytes,
            returned_bytes,
            symbols_returned,
            files_touched,
            outline_first: files_touched > 0,
            fallback: any_fallback,
        },
    ))
}

/// Extract compact outline lines across multiple files, opening a fresh read-only connection.
pub fn outline_batch_entries(
    db: &Path,
    root: &Path,
    paths: &[String],
    limit: usize,
) -> Result<(Vec<OutlineBatchEntry>, GraphReadStats)> {
    let c = crate::open_reader(db)?;
    outline_batch_entries_in(&c, root, paths, limit)
}

/// Bounded file outline with live line/byte counts, staleness check, and savings stats on an open connection.
fn outline_bounded_inner_in(
    c: &Connection,
    root: &Path,
    path: &str,
    limit: usize,
) -> Result<(Value, GraphReadStats)> {
    let norm = normalize_rel_path(path).map_err(|r| anyhow::anyhow!("{}", r.message()))?;
    let cap = limit.max(1);

    let file_row = lookup_file_row(c, &norm)?;

    let Some((file_id, indexed_sha)) = file_row else {
        if is_markdown_path(&norm)
            && let Ok(file) = safe_read_source(root, &norm)
        {
            let line_refs: Vec<&str> = file.text.lines().collect();
            let headings = parse_markdown_headings(&line_refs);
            let total = headings.len();
            let symbols: Vec<Value> = headings
                .into_iter()
                .take(cap)
                .map(|(start, end, name, level)| {
                    json!({
                        "name": name,
                        "kind": format!("h{level}"),
                        "signature": format!("{} {name}", "#".repeat(level)),
                        "lines": [start, end],
                    })
                })
                .collect();
            let payload = json!({
                "path": norm,
                "indexed": false,
                "mode": "markdown_headings",
                "symbols": symbols,
                "total_symbols": total,
                "truncated": total > symbols.len(),
                "total_lines": file.total_lines(),
                "file_bytes": file.bytes,
            });
            let returned_bytes = serialized_len(&payload);
            return Ok((
                payload,
                GraphReadStats {
                    op: "outline",
                    mode: "markdown_headings",
                    baseline_bytes: file.bytes,
                    returned_bytes,
                    symbols_returned: symbols.len(),
                    files_touched: 1,
                    outline_first: true,
                    fallback: false,
                },
            ));
        }
        let payload = json!({
            "path": norm,
            "indexed": false,
            "symbols": [],
            "note": "file is not in the code graph; use Read, Grep, or Glob directly",
        });
        let returned_bytes = serialized_len(&payload);
        return Ok((
            payload,
            GraphReadStats {
                op: "outline",
                mode: "fallback",
                baseline_bytes: 0,
                returned_bytes,
                symbols_returned: 0,
                files_touched: 0,
                outline_first: false,
                fallback: true,
            },
        ));
    };

    let total_symbols: usize = c.query_row(
        "SELECT count(*) FROM symbols WHERE file_id = ?1 AND kind != 'module'",
        [file_id],
        |r| r.get::<_, i64>(0),
    )? as usize;

    let mut stmt = c.prepare_cached(
        "SELECT s.name, s.kind, s.signature, s.line, s.end_line
         FROM symbols s
         WHERE s.file_id = ?1 AND s.kind != 'module'
         ORDER BY s.line
         LIMIT ?2",
    )?;
    let symbols: Vec<Value> = stmt
        .query_map(
            params![file_id, i64::try_from(cap).unwrap_or(i64::MAX)],
            |r| {
                Ok(json!({
                    "name": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "signature": r.get::<_, String>(2)?,
                    "lines": [r.get::<_, i64>(3)?, r.get::<_, i64>(4)?],
                }))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;

    let mut payload = json!({
        "path": norm,
        "indexed": true,
        "symbols": symbols,
        "total_symbols": total_symbols,
        "truncated": total_symbols > symbols.len(),
    });

    let mut baseline_bytes = 0usize;
    match safe_read_source(root, &norm) {
        Ok(file) => {
            baseline_bytes = file.bytes;
            payload["total_lines"] = json!(file.total_lines());
            payload["file_bytes"] = json!(file.bytes);
            payload["stale"] = json!(indexed_sha != file.sha256);
            if file.total_lines() > DEFAULT_OUTLINE_FIRST_LINES {
                payload["hint"] = json!(format!(
                    "Use footnote_code(op=\"read\", target=\"<symbol>\") for body+callers+callees, or target=\"{norm}:start-end\" for a slice."
                ));
            }
        }
        Err(reason) => {
            payload["stale"] = json!(true);
            payload["file_guard"] = json!(reason.code());
        }
    }

    let returned_bytes = serialized_len(&payload);
    let stats = GraphReadStats {
        op: "outline",
        mode: "outline",
        baseline_bytes,
        returned_bytes,
        symbols_returned: symbols.len(),
        files_touched: usize::from(baseline_bytes > 0),
        outline_first: true,
        fallback: false,
    };
    Ok((payload, stats))
}

/// Lookup one or more definitions matching `target` on an already-open graph reader,
/// optionally attaching guarded line-bounded bodies (or previews) plus callers and callees.
pub fn lookup_with_stats_in(
    c: &Connection,
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let guard = LazyCell::new(|| GuardCtx::new(root));
    let graph_root: String =
        c.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0))?;
    let limit = opts.limit.max(1);
    let targeted = opts.body == BodyMode::Preview;
    let matched_rows = matching_defs(c, target)?;

    // Cache guarded file reads per unique relative path so multi-symbol responses read each file once.
    let mut file_cache: BTreeMap<String, std::result::Result<GuardedFile, GuardReason>> =
        BTreeMap::new();
    let mut def_paths: BTreeSet<String> = BTreeSet::new();
    let mut all_paths: BTreeSet<String> = BTreeSet::new();
    let mut found = Vec::new();

    // First pass: gather graph edges and populate guarded file cache for definition files.
    let mut entries = Vec::with_capacity(matched_rows.len());
    for def in matched_rows {
        let edges = crate::lookup_shape::symbol_edges(c, &def, limit)?;
        def_paths.insert(def.path.clone());
        all_paths.insert(def.path.clone());
        for caller in &edges.callers {
            if let Some(cp) = caller["path"].as_str() {
                all_paths.insert(cp.to_string());
            }
        }
        if opts.body != BodyMode::None && !file_cache.contains_key(&def.path) {
            file_cache.insert(def.path.clone(), guard.read(&def.path));
        }
        entries.push((def, edges));
    }

    let stale = stale_paths(c, &all_paths, &file_cache, &guard)?;
    let stale_set: BTreeSet<&str> = stale.iter().map(String::as_str).collect();
    let attach_callers = match opts.caller_snippets {
        Some(v) => v,
        None => opts.auto_caller_snippets && opts.body == BodyMode::Full && entries.len() <= 2,
    };
    let mut remaining_caller_bytes = opts.max_caller_snippet_bytes;

    for (def, edges) in entries {
        let mut hit = if targeted {
            crate::lookup_shape::targeted_hit(&def, &edges)
        } else {
            crate::lookup_shape::full_hit(c, &def, edges, limit)?
        };
        if opts.body != BodyMode::None && def.line > 0 && def.end >= def.line {
            let skip_stale_preview = targeted && stale_set.contains(def.path.as_str());
            if !skip_stale_preview {
                attach_body(&mut hit, file_cache.get(&def.path), &def, targeted, opts);
            }
        }
        if attach_callers && opts.max_caller_snippets > 0 && remaining_caller_bytes > 0 {
            attach_caller_snippets(
                &mut hit,
                &def.path,
                &guard,
                &stale_set,
                &mut file_cache,
                opts,
                &mut remaining_caller_bytes,
            );
        }
        found.push(hit);
    }

    // Baseline bytes: full size of each unique definition file whose whole-file Read was avoided.
    let mut baseline_bytes = 0usize;
    for p in &def_paths {
        baseline_bytes += match file_cache.get(p) {
            Some(Ok(file)) => file.bytes,
            // A refused read is not tried again.
            Some(Err(_)) => 0,
            // No body was asked for: the file's size is what a whole-file read would have cost.
            None => guard.check(p).map_or(0, |checked| {
                usize::try_from(checked.meta.len()).unwrap_or(usize::MAX)
            }),
        };
    }

    let mut payload = json!({
        "root": graph_root,
        "origin": crate::origin(c)?,
        "symbols": found,
        "stale": stale,
    });
    crate::sync::annotate(db, &mut payload);
    let returned_bytes = serialized_len(&payload);
    let symbols_returned = payload["symbols"].as_array().map_or(0, Vec::len);
    let mode = match opts.body {
        BodyMode::None => "symbol",
        BodyMode::Preview => "symbol_targeted",
        BodyMode::Full => "symbol_body",
    };
    let stats = GraphReadStats {
        op: "symbol",
        mode,
        baseline_bytes,
        returned_bytes,
        symbols_returned,
        files_touched: def_paths.len(),
        outline_first: false,
        fallback: symbols_returned == 0,
    };
    Ok((payload, stats))
}

/// Definitions matching `target` (`name`, `qualifier::name` or `path::name`), at most ten.
fn matching_defs(c: &Connection, target: &str) -> Result<Vec<crate::lookup_shape::Def>> {
    use crate::lookup_shape::{DEF_COLUMNS, Def};
    let (name, qualifier, file_filter) = match parse_symbol_query(target) {
        ReadTarget::Symbol {
            name,
            qualifier,
            file_filter,
        } => (name, qualifier, file_filter),
        _ => (target.trim().to_string(), None, None),
    };
    let raw_rows: Vec<Def> = if let Some(ref fpath) = file_filter {
        let mut defs = c.prepare_cached(&format!(
            "SELECT {DEF_COLUMNS}
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND f.path = ?2 AND s.kind != 'module'
             ORDER BY s.line LIMIT 10"
        ))?;
        let rows = defs.query_map(params![&name, fpath], Def::from_row)?;
        rows.collect::<rusqlite::Result<_>>()?
    } else {
        let row_cap: i64 = if qualifier.is_some() { 100 } else { 10 };
        let mut defs = c.prepare_cached(&format!(
            "SELECT {DEF_COLUMNS}
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND s.kind != 'module'
             ORDER BY f.path, s.line LIMIT ?2"
        ))?;
        let rows = defs.query_map(params![&name, row_cap], Def::from_row)?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    Ok(raw_rows
        .into_iter()
        .filter(|d| {
            qualifier
                .as_deref()
                .is_none_or(|q| qualifier_matches(q, &d.path, &d.signature, &d.scip))
        })
        .take(10)
        .collect())
}

/// Answer files changed since indexing. A file already read for the answer is compared by its hash. Any other file is
/// current without being read when its `stamps` row (size and time on disk, outside the racy window) still vouches for the
/// indexed hash, as [`crate::sync::check`] decides; the rest are hashed through the guarded read. A file the guard refuses
/// (a link, over the size cap, outside the root) is not vouched for, so it is stale, as a missing one is.
pub(crate) fn stale_paths<'p>(
    c: &Connection,
    paths: impl IntoIterator<Item = &'p String>,
    file_cache: &BTreeMap<String, std::result::Result<GuardedFile, GuardReason>>,
    guard: &GuardCtx,
) -> Result<Vec<String>> {
    let path_list: Vec<&String> = paths.into_iter().collect();
    if path_list.is_empty() {
        return Ok(Vec::new());
    }
    let racy_from = crate::sync::stamps_racy_from(c);
    type RowInfo = (String, Option<i64>, Option<i64>, Option<String>);
    let mut rows: std::collections::HashMap<String, RowInfo> =
        std::collections::HashMap::with_capacity(path_list.len());
    const CHUNK: usize = 500;
    for chunk in path_list.chunks(CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = if racy_from.is_some() {
            format!(
                "SELECT f.path, f.sha256, s.size, s.mtime, s.sha256
                 FROM files f LEFT JOIN stamps s ON s.path = f.path
                 WHERE f.path IN ({placeholders})"
            )
        } else {
            format!(
                "SELECT path, sha256, NULL, NULL, NULL
                 FROM files
                 WHERE path IN ({placeholders})"
            )
        };
        let mut stmt = c.prepare(&sql)?;
        let mapped = stmt.query_map(
            rusqlite::params_from_iter(chunk.iter().map(|p| p.as_str())),
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ),
                ))
            },
        )?;
        for item in mapped {
            let (path, info) = item?;
            rows.insert(path, info);
        }
    }
    let mut stale = Vec::new();
    for p in path_list {
        let row = rows.get(p.as_str());
        let indexed = row.map(|r| r.0.as_str());
        let current = if let Some(cached) = file_cache.get(p) {
            cached.as_ref().ok().map(|f| f.sha256.as_str()) == indexed
        } else {
            match guard.check(p) {
                Err(_) => indexed.is_none(),
                Ok(checked) => {
                    let vouched = match (row, racy_from) {
                        (Some((sha, Some(size), Some(mtime), Some(stamp_sha))), Some(from)) => {
                            stamp_sha == sha
                                && crate::sync::stamp_holds(
                                    &checked.meta,
                                    u64::try_from(*size).unwrap_or(u64::MAX),
                                    *mtime,
                                    from,
                                )
                        }
                        _ => false,
                    };
                    vouched
                        || GuardCtx::read_checked(checked)
                            .ok()
                            .map(|f| f.sha256)
                            .as_deref()
                            == indexed
                }
            }
        };
        if !current {
            stale.push(p.clone());
        }
    }
    Ok(stale)
}

/// Attaches the guarded body (or, when `targeted`, a short preview) of `def` to `hit`, or the guard's refusal.
fn attach_body(
    hit: &mut Value,
    cached: Option<&std::result::Result<GuardedFile, GuardReason>>,
    def: &crate::lookup_shape::Def,
    targeted: bool,
    opts: ReadOptions,
) {
    match cached {
        Some(Ok(file)) => {
            let max_lines = if targeted {
                PREVIEW_MAX_LINES
            } else {
                opts.max_body_lines
            };
            let sliced = slice_guarded_text(
                &file.text,
                def.line as usize,
                def.end as usize,
                max_lines,
                opts.max_body_bytes,
            );
            if targeted {
                hit["preview"] = json!(
                    sliced
                        .text
                        .chars()
                        .take(PREVIEW_MAX_CHARS)
                        .collect::<String>()
                );
            } else {
                hit["body"] = json!(sliced.text);
                if let Some(cut) = sliced.cut_at_lines {
                    hit["body_cut_at"] = json!(cut);
                }
                if sliced.truncated_bytes {
                    hit["body_truncated_bytes"] = json!(true);
                }
            }
        }
        Some(Err(reason)) => {
            hit["body_error"] = json!(reason.code());
        }
        None => {}
    }
}

/// Lookup one or more definitions matching `target`, opening a fresh read-only graph connection.
pub fn lookup_with_stats(
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let c = crate::open_reader(db)?;
    lookup_with_stats_in(&c, db, root, target, opts)
}

fn attach_caller_snippets(
    hit: &mut Value,
    def_path: &str,
    guard: &GuardCtx,
    stale_set: &BTreeSet<&str>,
    file_cache: &mut BTreeMap<String, std::result::Result<GuardedFile, GuardReason>>,
    opts: ReadOptions,
    remaining_bytes: &mut usize,
) {
    let Some(callers) = hit.get_mut("callers").and_then(Value::as_array_mut) else {
        return;
    };
    let mut cross_indices = Vec::new();
    let mut same_indices = Vec::new();
    for (idx, edge) in callers.iter().enumerate() {
        if edge["path"].as_str() == Some(def_path) {
            same_indices.push(idx);
        } else {
            cross_indices.push(idx);
        }
    }
    let ctx = opts.caller_context_lines;
    let max_lines = ctx.saturating_mul(2).saturating_add(1);
    let mut attached = 0usize;
    for idx in cross_indices.into_iter().chain(same_indices) {
        if attached >= opts.max_caller_snippets || *remaining_bytes == 0 {
            break;
        }
        let Some(caller_path) = callers[idx]
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        if stale_set.contains(caller_path.as_str()) {
            continue;
        }
        let call_line = callers[idx]
            .get("lines")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_i64)
            .or_else(|| callers[idx].get("line").and_then(Value::as_i64));
        let Some(line) = call_line
            .and_then(|l| usize::try_from(l).ok())
            .filter(|&l| l >= 1)
        else {
            continue;
        };
        if !file_cache.contains_key(&caller_path) {
            file_cache.insert(caller_path.clone(), guard.read(&caller_path));
        }
        let Some(Ok(caller_file)) = file_cache.get(&caller_path) else {
            continue;
        };
        let start = line.saturating_sub(ctx).max(1);
        let end = line.saturating_add(ctx);
        let sliced = slice_guarded_text(&caller_file.text, start, end, max_lines, *remaining_bytes);
        if sliced.text.is_empty() || sliced.text.len() > *remaining_bytes {
            continue;
        }
        *remaining_bytes -= sliced.text.len();
        if let Some(obj) = callers[idx].as_object_mut() {
            obj.insert("snippet".into(), json!(sliced.text));
            obj.insert(
                "snippet_lines".into(),
                json!([sliced.start_line, sliced.end_line]),
            );
            attached += 1;
        }
    }
}

/// Unified graph-first read on an already-open graph reader, with the graph's `graph` block (#415, #597).
pub fn graph_read_in(
    c: &Connection,
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let (mut v, stats) = graph_read_inner_in(c, db, root, target, opts)?;
    crate::sync::annotate(db, &mut v);
    Ok((v, stats))
}

/// Unified graph-first read (see `graph_read_in`), opening a fresh read-only connection.
pub fn graph_read(
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let c = crate::open_reader(db)?;
    graph_read_in(&c, db, root, target, opts)
}

/// Unified graph-first read (`footnote_code(op="read", target=...)`):
/// - Symbol target (`foo`, `mod::foo`, `src/a.rs::foo`): returns guarded body + callers + callees in one call.
/// - Large indexed file target (`src/big.rs`): returns its outline FIRST before any slice is read.
/// - Small indexed file target (`src/small.rs`): returns outline + bounded source in one call.
/// - Explicit slice target (`src/big.rs:40-85`): returns guarded line-bounded slice + enclosing symbols.
/// - Unindexed file or missing symbol: returns a clean `fallback` response pointing to normal Read/Grep/Glob.
fn graph_read_inner_in(
    c: &Connection,
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let trimmed = target.trim();
    ensure!(!trimmed.is_empty(), "`target` must not be empty");

    match parse_read_target(trimmed, Some(c)) {
        ReadTarget::FileSlice { path, start, end } => {
            graph_read_file_slice(c, root, &path, start, end, opts)
        }
        ReadTarget::File(path) => graph_read_file(c, root, &path, opts),
        ReadTarget::Symbol { .. } => {
            let sym_opts = ReadOptions {
                body: BodyMode::Full,
                ..opts
            };
            let (mut payload, mut stats) = lookup_with_stats_in(c, db, root, trimmed, sym_opts)?;
            stats.op = "read";
            if stats.symbols_returned == 0 {
                payload["mode"] = json!("fallback");
                payload["indexed"] = json!(false);
                payload["target"] = json!(trimmed);
                payload["note"] =
                    json!("symbol not found in the code graph; use Grep, Glob, or Read directly");
                stats.mode = "fallback";
                stats.fallback = true;
                stats.returned_bytes = serialized_len(&payload);
            } else {
                payload["mode"] = json!("symbol");
                stats.mode = "symbol";
                stats.returned_bytes = serialized_len(&payload);
            }
            Ok((payload, stats))
        }
    }
}

fn graph_read_file(
    c: &Connection,
    root: &Path,
    path: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let norm = normalize_rel_path(path).map_err(|r| anyhow::anyhow!("{}", r.message()))?;
    let file_row = lookup_file_row(c, &norm)?;

    let Some((file_id, indexed_sha)) = file_row else {
        if opts.read_unindexed_files {
            match safe_read_source(root, &norm) {
                Ok(file) => {
                    let total_lines = file.total_lines();
                    if is_markdown_path(&norm) && total_lines > opts.outline_threshold_lines {
                        let outline_cap = opts.limit.max(DEFAULT_OUTLINE_LIMIT);
                        let (compact_outline, total_symbols) =
                            compact_markdown_outline(&file.text, outline_cap);
                        if !compact_outline.is_empty() {
                            let symbols_returned = compact_outline.len();
                            let payload = json!({
                                "mode": "outline_first",
                                "indexed": false,
                                "path": norm,
                                "total_lines": total_lines,
                                "file_bytes": file.bytes,
                                "total_symbols": total_symbols,
                                "truncated": total_symbols > symbols_returned,
                                "outline": compact_outline,
                                "hint": format!(
                                    "Large markdown file ({total_lines} lines) outlined first; call target=\"{norm}:start-end\" for a slice or Read(offset, limit).",
                                ),
                            });
                            let returned_bytes = serialized_len(&payload);
                            return Ok((
                                payload,
                                GraphReadStats {
                                    op: "read",
                                    mode: "outline_first",
                                    baseline_bytes: file.bytes,
                                    returned_bytes,
                                    symbols_returned,
                                    files_touched: 1,
                                    outline_first: true,
                                    fallback: false,
                                },
                            ));
                        }
                    }
                    let slice_lines = opts.outline_threshold_lines.max(opts.max_body_lines);
                    let sliced = slice_guarded_text(
                        &file.text,
                        1,
                        total_lines.max(1),
                        slice_lines,
                        opts.max_body_bytes,
                    );
                    let payload = build_slice_payload(
                        "file_slice",
                        false,
                        &norm,
                        total_lines,
                        file.bytes,
                        &sliced,
                    );
                    let returned_bytes = serialized_len(&payload);
                    return Ok((
                        payload,
                        GraphReadStats {
                            op: "read",
                            mode: "file_slice",
                            baseline_bytes: file.bytes,
                            returned_bytes,
                            symbols_returned: 0,
                            files_touched: 1,
                            outline_first: false,
                            fallback: false,
                        },
                    ));
                }
                Err(
                    r @ (GuardReason::PathEscape | GuardReason::Symlink | GuardReason::Excluded),
                ) => {
                    bail!("{norm}: {}", r.message());
                }
                Err(_) => {}
            }
        }
        let payload = json!({
            "mode": "fallback",
            "indexed": false,
            "path": norm,
            "note": "file is not in the code graph; use Read, Grep, or Glob directly",
        });
        let returned_bytes = serialized_len(&payload);
        return Ok((
            payload,
            GraphReadStats {
                op: "read",
                mode: "fallback",
                baseline_bytes: 0,
                returned_bytes,
                symbols_returned: 0,
                files_touched: 0,
                outline_first: false,
                fallback: true,
            },
        ));
    };

    let file =
        safe_read_source(root, &norm).map_err(|r| anyhow::anyhow!("{norm}: {}", r.message()))?;
    let outline_cap = opts.limit.max(DEFAULT_OUTLINE_LIMIT);
    let total_symbols: usize = c.query_row(
        "SELECT count(*) FROM symbols
         WHERE file_id = ?1 AND kind != 'module' AND kind != 'other' AND trim(name) != ''",
        [file_id],
        |r| r.get::<_, i64>(0),
    )? as usize;
    let mut stmt = c.prepare_cached(
        "SELECT s.name, s.kind, s.line, s.end_line
         FROM symbols s
         WHERE s.file_id = ?1 AND s.kind != 'module' AND s.kind != 'other' AND trim(name) != ''
         ORDER BY s.line
         LIMIT ?2",
    )?;
    let compact_outline: Vec<String> = stmt
        .query_map(
            params![file_id, i64::try_from(outline_cap).unwrap_or(i64::MAX)],
            |r| {
                let name: String = r.get(0)?;
                let kind: String = r.get(1)?;
                let start: i64 = r.get(2)?;
                let end: i64 = r.get(3)?;
                Ok(format!("{start}-{end} {kind} {}", name.trim()))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    let symbols_returned = compact_outline.len();
    let truncated_symbols = total_symbols > symbols_returned;

    let total_lines = file.total_lines();
    if total_lines > opts.outline_threshold_lines && !compact_outline.is_empty() {
        let payload = json!({
            "mode": "outline_first",
            "indexed": true,
            "path": norm,
            "total_lines": total_lines,
            "file_bytes": file.bytes,
            "stale": indexed_sha != file.sha256,
            "total_symbols": total_symbols,
            "truncated": truncated_symbols,
            "outline": compact_outline,
            "hint": format!(
                "Large file ({total_lines} lines) outlined first; call footnote_code(op=\"read\", target=\"<symbol>\") for body+callers+callees, target=\"{norm}:start-end\" for a slice, or Read(offset, limit).",
            ),
        });
        let returned_bytes = serialized_len(&payload);
        return Ok((
            payload,
            GraphReadStats {
                op: "read",
                mode: "outline_first",
                baseline_bytes: file.bytes,
                returned_bytes,
                symbols_returned,
                files_touched: 1,
                outline_first: true,
                fallback: false,
            },
        ));
    }

    // Small/medium indexed file (or file with no non-module symbols): return bounded source + compact outline.
    let slice_lines = opts.outline_threshold_lines.max(opts.max_body_lines);
    let sliced = slice_guarded_text(
        &file.text,
        1,
        total_lines.max(1),
        slice_lines,
        opts.max_body_bytes,
    );
    let mut payload =
        build_slice_payload("file_slice", true, &norm, total_lines, file.bytes, &sliced);
    payload["stale"] = json!(indexed_sha != file.sha256);
    if !compact_outline.is_empty() {
        payload["outline"] = json!(compact_outline);
        if truncated_symbols {
            payload["total_symbols"] = json!(total_symbols);
            payload["truncated"] = json!(true);
        }
    }
    let returned_bytes = serialized_len(&payload);
    Ok((
        payload,
        GraphReadStats {
            op: "read",
            mode: "file_slice",
            baseline_bytes: file.bytes,
            returned_bytes,
            symbols_returned,
            files_touched: 1,
            outline_first: false,
            fallback: false,
        },
    ))
}

fn graph_read_file_slice(
    c: &Connection,
    root: &Path,
    path: &str,
    start: usize,
    end: usize,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let norm = normalize_rel_path(path).map_err(|r| anyhow::anyhow!("{}", r.message()))?;
    let file_row = lookup_file_row(c, &norm)?;

    let Some((file_id, indexed_sha)) = file_row else {
        match safe_read_source(root, &norm) {
            Ok(file) => {
                let total_lines = file.total_lines();
                let clamped_end = end.min(total_lines.max(start));
                let sliced = slice_guarded_text(
                    &file.text,
                    start,
                    clamped_end,
                    opts.max_body_lines,
                    opts.max_body_bytes,
                );
                let mut payload =
                    build_slice_payload("slice", false, &norm, total_lines, file.bytes, &sliced);
                payload["enclosing_symbols"] = json!([]);
                let returned_bytes = serialized_len(&payload);
                return Ok((
                    payload,
                    GraphReadStats {
                        op: "read",
                        mode: "slice",
                        baseline_bytes: file.bytes,
                        returned_bytes,
                        symbols_returned: 0,
                        files_touched: 1,
                        outline_first: false,
                        fallback: false,
                    },
                ));
            }
            Err(r @ (GuardReason::PathEscape | GuardReason::Symlink | GuardReason::Excluded)) => {
                bail!("{norm}: {}", r.message());
            }
            Err(_) => {
                let payload = json!({
                    "mode": "fallback",
                    "indexed": false,
                    "path": norm,
                    "requested_lines": [start, end],
                    "note": "file is not in the code graph; use Read, Grep, or Glob directly",
                });
                let returned_bytes = serialized_len(&payload);
                return Ok((
                    payload,
                    GraphReadStats {
                        op: "read",
                        mode: "fallback",
                        baseline_bytes: 0,
                        returned_bytes,
                        symbols_returned: 0,
                        files_touched: 0,
                        outline_first: false,
                        fallback: true,
                    },
                ));
            }
        }
    };

    let file =
        safe_read_source(root, &norm).map_err(|r| anyhow::anyhow!("{norm}: {}", r.message()))?;
    let total_lines = file.total_lines();
    let clamped_end = end.min(total_lines.max(start));
    let sliced = slice_guarded_text(
        &file.text,
        start,
        clamped_end,
        opts.max_body_lines,
        opts.max_body_bytes,
    );

    let mut stmt = c.prepare_cached(
        "SELECT s.name, s.kind, s.signature, s.line, s.end_line
         FROM symbols s
         WHERE s.file_id = ?1 AND s.kind != 'module' AND s.line <= ?2 AND s.end_line >= ?3
         ORDER BY s.line
         LIMIT 20",
    )?;
    let enclosing: Vec<Value> = stmt
        .query_map(
            params![
                file_id,
                i64::try_from(end).unwrap_or(i64::MAX),
                i64::try_from(start).unwrap_or(i64::MAX)
            ],
            |r| {
                Ok(json!({
                    "name": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "signature": r.get::<_, String>(2)?,
                    "lines": [r.get::<_, i64>(3)?, r.get::<_, i64>(4)?],
                }))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;

    let mut payload = build_slice_payload("slice", true, &norm, total_lines, file.bytes, &sliced);
    payload["stale"] = json!(indexed_sha != file.sha256);
    payload["enclosing_symbols"] = json!(enclosing);
    let returned_bytes = serialized_len(&payload);
    let symbols_returned = payload["enclosing_symbols"].as_array().map_or(0, Vec::len);
    Ok((
        payload,
        GraphReadStats {
            op: "read",
            mode: "slice",
            baseline_bytes: file.bytes,
            returned_bytes,
            symbols_returned,
            files_touched: 1,
            outline_first: false,
            fallback: false,
        },
    ))
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_len(value: &Value) -> usize {
    let mut counter = CountingWriter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Pre-edit read/search telemetry & paired comparison benchmark evaluation (#46)
// ---------------------------------------------------------------------------

/// Event kinds tracked prior to the first edit of a task.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreEditEventKind {
    GraphRead,
    FileRead,
    Search,
    Edit,
}

/// Summary of read/search bytes, estimated tokens, and turns before the first edit in one task arm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskMetrics {
    pub task_id: String,
    pub arm: String,
    pub read_bytes_before_edit: usize,
    pub search_bytes_before_edit: usize,
    pub turns_before_first_edit: usize,
    pub graph_reads_before_edit: usize,
    pub fallback_reads_before_edit: usize,
    pub outline_first_count: usize,
    pub first_edit_recorded: bool,
    pub task_success: bool,
}

impl TaskMetrics {
    #[must_use]
    pub const fn total_bytes_before_edit(&self) -> usize {
        self.read_bytes_before_edit + self.search_bytes_before_edit
    }

    #[must_use]
    pub const fn read_tokens_before_edit(&self) -> usize {
        estimate_tokens(self.read_bytes_before_edit)
    }

    #[must_use]
    pub const fn search_tokens_before_edit(&self) -> usize {
        estimate_tokens(self.search_bytes_before_edit)
    }

    #[must_use]
    pub const fn total_tokens_before_edit(&self) -> usize {
        estimate_tokens(self.total_bytes_before_edit())
    }

    /// Privacy-safe JSONL record (counts and bytes only; never source text or file paths).
    #[must_use]
    pub fn to_telemetry_json(&self) -> Value {
        json!({
            "t": footnote_core::audit::now_ms(),
            "tool": "lean_c1_task",
            "task_id": self.task_id,
            "arm": self.arm,
            "read_bytes_before_edit": self.read_bytes_before_edit,
            "search_bytes_before_edit": self.search_bytes_before_edit,
            "total_bytes_before_edit": self.total_bytes_before_edit(),
            "read_tokens_before_edit": self.read_tokens_before_edit(),
            "search_tokens_before_edit": self.search_tokens_before_edit(),
            "total_tokens_before_edit": self.total_tokens_before_edit(),
            "turns_before_first_edit": self.turns_before_first_edit,
            "graph_reads_before_edit": self.graph_reads_before_edit,
            "fallback_reads_before_edit": self.fallback_reads_before_edit,
            "outline_first_count": self.outline_first_count,
            "task_success": self.task_success,
        })
    }

    /// Append one privacy-safe JSONL telemetry row to `log_path`.
    pub fn append_telemetry_jsonl(&self, log_path: &Path) -> Result<()> {
        if let Some(parent) = log_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        footnote_core::state::append_line(log_path, &self.to_telemetry_json().to_string())?;
        Ok(())
    }
}

/// Stateful per-task tracker that freezes read/search/turn counts at the first edit.
#[derive(Debug, Clone)]
pub struct PreEditTracker {
    metrics: TaskMetrics,
}

impl PreEditTracker {
    #[must_use]
    pub fn new(task_id: impl Into<String>, arm: impl Into<String>) -> Self {
        Self {
            metrics: TaskMetrics {
                task_id: task_id.into(),
                arm: arm.into(),
                read_bytes_before_edit: 0,
                search_bytes_before_edit: 0,
                turns_before_first_edit: 0,
                graph_reads_before_edit: 0,
                fallback_reads_before_edit: 0,
                outline_first_count: 0,
                first_edit_recorded: false,
                task_success: false,
            },
        }
    }

    /// Record one graph-first read turn (`footnote_code`). Ignored for pre-edit totals once edited.
    pub fn record_graph_read(&mut self, stats: &GraphReadStats) {
        if self.metrics.first_edit_recorded {
            return;
        }
        self.metrics.turns_before_first_edit += 1;
        self.metrics.read_bytes_before_edit += stats.returned_bytes;
        self.metrics.graph_reads_before_edit += 1;
        if stats.outline_first {
            self.metrics.outline_first_count += 1;
        }
        if stats.fallback {
            self.metrics.fallback_reads_before_edit += 1;
        }
    }

    /// Record one normal file `Read` turn. Ignored for pre-edit totals once edited.
    pub fn record_file_read(&mut self, bytes: usize) {
        if self.metrics.first_edit_recorded {
            return;
        }
        self.metrics.turns_before_first_edit += 1;
        self.metrics.read_bytes_before_edit += bytes;
    }

    /// Record one `Grep`/`Glob` search turn. Ignored for pre-edit totals once edited.
    pub fn record_search(&mut self, bytes: usize) {
        if self.metrics.first_edit_recorded {
            return;
        }
        self.metrics.turns_before_first_edit += 1;
        self.metrics.search_bytes_before_edit += bytes;
    }

    /// Mark the first edit boundary; subsequent reads/searches do not inflate pre-edit totals.
    pub fn record_first_edit(&mut self) {
        self.metrics.first_edit_recorded = true;
    }

    /// Finalize the task with its verified correctness outcome.
    #[must_use]
    pub fn finish(mut self, task_success: bool) -> TaskMetrics {
        self.metrics.task_success = task_success;
        self.metrics
    }
}

/// Per-task paired delta between bare (Read/Grep/Glob) and graph-first arms.
#[derive(Debug, Clone, PartialEq)]
pub struct PairedTaskDelta {
    pub task_id: String,
    pub bare_bytes: usize,
    pub graph_bytes: usize,
    pub bare_tokens: usize,
    pub graph_tokens: usize,
    pub bare_turns: usize,
    pub graph_turns: usize,
    pub bare_success: bool,
    pub graph_success: bool,
}

/// Aggregate paired comparison report verifying the three Issue #46 acceptance gates.
#[derive(Debug, Clone, PartialEq)]
pub struct PairedComparisonReport {
    pub tasks: Vec<PairedTaskDelta>,
    pub bare_total_bytes: usize,
    pub graph_total_bytes: usize,
    pub bare_total_tokens: usize,
    pub graph_total_tokens: usize,
    pub bare_total_turns: usize,
    pub graph_total_turns: usize,
    pub bare_successes: usize,
    pub graph_successes: usize,
    pub bytes_reduction_pct: f64,
    pub tokens_reduction_pct: f64,
    pub turns_reduction_pct: f64,
    pub lower_tokens: bool,
    pub lower_turns: bool,
    pub success_unchanged: bool,
    pub all_gates_passed: bool,
}

/// Pair bare and graph-first task metrics by `task_id` and evaluate Issue #46 gates.
pub fn compare_paired(
    bare: &[TaskMetrics],
    graph: &[TaskMetrics],
) -> Result<PairedComparisonReport> {
    ensure!(
        !bare.is_empty() && bare.len() == graph.len(),
        "paired comparison requires equal non-empty bare and graph task slices"
    );
    let by_id: BTreeMap<&str, &TaskMetrics> =
        graph.iter().map(|m| (m.task_id.as_str(), m)).collect();
    let mut tasks = Vec::with_capacity(bare.len());

    let mut bare_total_bytes = 0usize;
    let mut graph_total_bytes = 0usize;
    let mut bare_total_tokens = 0usize;
    let mut graph_total_tokens = 0usize;
    let mut bare_total_turns = 0usize;
    let mut graph_total_turns = 0usize;
    let mut bare_successes = 0usize;
    let mut graph_successes = 0usize;

    for b in bare {
        let Some(&g) = by_id.get(b.task_id.as_str()) else {
            bail!("missing graph arm measurement for task `{}`", b.task_id);
        };
        let b_bytes = b.total_bytes_before_edit();
        let g_bytes = g.total_bytes_before_edit();
        let b_toks = b.total_tokens_before_edit();
        let g_toks = g.total_tokens_before_edit();
        bare_total_bytes += b_bytes;
        graph_total_bytes += g_bytes;
        bare_total_tokens += b_toks;
        graph_total_tokens += g_toks;
        bare_total_turns += b.turns_before_first_edit;
        graph_total_turns += g.turns_before_first_edit;
        bare_successes += usize::from(b.task_success);
        graph_successes += usize::from(g.task_success);

        tasks.push(PairedTaskDelta {
            task_id: b.task_id.clone(),
            bare_bytes: b_bytes,
            graph_bytes: g_bytes,
            bare_tokens: b_toks,
            graph_tokens: g_toks,
            bare_turns: b.turns_before_first_edit,
            graph_turns: g.turns_before_first_edit,
            bare_success: b.task_success,
            graph_success: g.task_success,
        });
    }

    let pct_drop = |before: usize, after: usize| -> f64 {
        if before == 0 {
            0.0
        } else {
            ((before as f64 - after as f64) / before as f64) * 100.0
        }
    };

    let bytes_reduction_pct = pct_drop(bare_total_bytes, graph_total_bytes);
    let tokens_reduction_pct = pct_drop(bare_total_tokens, graph_total_tokens);
    let turns_reduction_pct = pct_drop(bare_total_turns, graph_total_turns);
    let lower_tokens = graph_total_tokens < bare_total_tokens;
    let lower_turns = graph_total_turns < bare_total_turns;
    let success_unchanged = graph_successes == bare_successes
        && tasks.iter().all(|t| t.bare_success == t.graph_success);

    Ok(PairedComparisonReport {
        tasks,
        bare_total_bytes,
        graph_total_bytes,
        bare_total_tokens,
        graph_total_tokens,
        bare_total_turns,
        graph_total_turns,
        bare_successes,
        graph_successes,
        bytes_reduction_pct,
        tokens_reduction_pct,
        turns_reduction_pct,
        lower_tokens,
        lower_turns,
        success_unchanged,
        all_gates_passed: lower_tokens && lower_turns && success_unchanged,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_rel_path_rejects_traversal_and_absolute_paths() {
        assert_eq!(normalize_rel_path("src/lib.rs"), Ok("src/lib.rs".into()));
        assert_eq!(normalize_rel_path("./src\\a.rs"), Ok("src/a.rs".into()));
        for bad in [
            "",
            "   ",
            "../secret.txt",
            "src/../../secret.txt",
            "/etc/passwd",
            "\\windows\\system32\\cmd.exe",
            "C:\\Users\\secret.txt",
            "C:/Users/secret.txt",
            "src/a\0b.rs",
            "src/a\nb.rs",
        ] {
            assert_eq!(
                normalize_rel_path(bad),
                Err(GuardReason::PathEscape),
                "expected PathEscape for {bad:?}"
            );
        }
    }

    #[test]
    fn slice_guarded_text_bounds_lines_and_bytes_on_utf8_boundaries() {
        let text = "line1\nline2\nline3\nline4\nline5\n";
        let s = slice_guarded_text(text, 2, 5, 2, 1024);
        assert_eq!(s.text, "line2\nline3");
        assert_eq!((s.start_line, s.end_line), (2, 3));
        assert!(s.truncated_lines);
        assert_eq!(s.cut_at_lines, Some(2));
        assert!(!s.truncated_bytes);

        // Multi-byte UTF-8 boundary check: "é" is 2 bytes; capping at 5 bytes must never panic.
        let utf8 = "héllo_world\nsecond_line\n";
        let capped = slice_guarded_text(utf8, 1, 2, 10, 5);
        assert!(capped.truncated_bytes);
        assert!(capped.text.len() <= 5);
        assert_eq!(capped.text, "héll");
    }

    #[test]
    fn slice_guarded_text_preserves_leading_blank_lines() {
        let s = slice_guarded_text("a\n\n\nb", 2, 4, 10, 100);
        assert_eq!(s.text, "\n\nb");
        assert_eq!((s.start_line, s.end_line), (2, 4));
        assert!(!s.truncated_lines);
        assert!(!s.truncated_bytes);

        let capped = slice_guarded_text("a\n\n\nbcdef", 2, 4, 10, 4);
        assert_eq!(capped.text, "\n\nbc");
        assert_eq!((capped.start_line, capped.end_line), (2, 4));
        assert!(capped.truncated_bytes);
    }

    #[test]
    fn parse_read_target_distinguishes_slices_files_and_qualified_symbols() {
        assert_eq!(
            parse_read_target("src/billing.rs:42-68", None),
            ReadTarget::FileSlice {
                path: "src/billing.rs".into(),
                start: 42,
                end: 68
            }
        );
        assert_eq!(
            parse_read_target("src/billing.rs:42", None),
            ReadTarget::FileSlice {
                path: "src/billing.rs".into(),
                start: 42,
                end: 42
            }
        );
        assert_eq!(
            parse_read_target("src/billing.rs::compute_fee", None),
            ReadTarget::Symbol {
                name: "compute_fee".into(),
                qualifier: None,
                file_filter: Some("src/billing.rs".into())
            }
        );
        assert_eq!(
            parse_read_target("billing::compute_fee", None),
            ReadTarget::Symbol {
                name: "compute_fee".into(),
                qualifier: Some("billing".into()),
                file_filter: None
            }
        );
        assert_eq!(
            parse_read_target("src/billing.rs", None),
            ReadTarget::File("src/billing.rs".into())
        );
        assert_eq!(
            parse_read_target("compute_fee", None),
            ReadTarget::Symbol {
                name: "compute_fee".into(),
                qualifier: None,
                file_filter: None
            }
        );
    }

    #[test]
    fn safe_read_source_rejects_binary_oversized_and_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("bin.rs"), b"fn a() {}\0\x01\x02").unwrap();
        assert_eq!(
            safe_read_source(dir.path(), "bin.rs").unwrap_err(),
            GuardReason::BinaryFile
        );

        fs::write(dir.path().join("bad_utf8.rs"), [0xff, 0xfe, b'a']).unwrap();
        assert_eq!(
            safe_read_source(dir.path(), "bad_utf8.rs").unwrap_err(),
            GuardReason::InvalidUtf8
        );

        let huge = vec![b'a'; (MAX_SOURCE_FILE_BYTES as usize) + 16];
        fs::write(dir.path().join("huge.rs"), huge).unwrap();
        assert_eq!(
            safe_read_source(dir.path(), "huge.rs").unwrap_err(),
            GuardReason::FileTooLarge
        );
    }

    #[test]
    fn safe_read_source_refuses_git_metadata_and_footnoteignore_matches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".footnoteignore"), ".env\nsecrets/\n*.pem\n").unwrap();
        for (rel, body) in [
            (".env", "API_KEY=secret"),
            ("secrets/token.txt", "tok"),
            ("deep/key.pem", "pem"),
            (".git/config", "[core]"),
            (".git/hooks/pre-commit", "#!/bin/sh"),
            ("sub/.git/config", "[core]"),
        ] {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        fs::write(root.join("ok.rs"), "fn ok() {}").unwrap();

        for rel in [
            ".env",
            "secrets/token.txt",
            "deep/key.pem",
            ".git/config",
            ".git/hooks/pre-commit",
            "sub/.git/config",
            ".GIT/config",
            ".git./config",
            "./.git/config",
            ".git\\config",
            "GIT~1/config",
        ] {
            let err = safe_read_source(root, rel).unwrap_err();
            assert!(
                matches!(
                    err,
                    GuardReason::Excluded | GuardReason::Missing | GuardReason::PathEscape
                ),
                "{rel}: {err:?}"
            );
            if rel != ".git./config" && root.join(rel).exists() {
                assert_eq!(err, GuardReason::Excluded, "{rel}");
            }
        }
        assert_eq!(
            safe_read_source(root, ".env").unwrap_err(),
            GuardReason::Excluded
        );
        assert_eq!(
            safe_read_source(root, ".git/config").unwrap_err(),
            GuardReason::Excluded
        );
        assert!(safe_read_source(root, "ok.rs").is_ok());
    }

    #[test]
    fn pre_edit_tracker_freezes_counters_at_first_edit() {
        let mut t = PreEditTracker::new("t1", "graph");
        t.record_graph_read(&GraphReadStats {
            op: "read",
            mode: "symbol",
            baseline_bytes: 20_000,
            returned_bytes: 800,
            symbols_returned: 1,
            files_touched: 1,
            outline_first: false,
            fallback: false,
        });
        t.record_first_edit();
        // Post-edit reads/searches must not change pre-edit metrics.
        t.record_file_read(50_000);
        t.record_search(10_000);
        let m = t.finish(true);
        assert_eq!(m.read_bytes_before_edit, 800);
        assert_eq!(m.search_bytes_before_edit, 0);
        assert_eq!(m.turns_before_first_edit, 1);
        assert_eq!(m.total_tokens_before_edit(), 200);
        assert!(m.task_success);
    }

    #[test]
    fn guard_ctx_parses_footnoteignore_once_and_keeps_guards_identical() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join(".footnoteignore"),
            ".env
secret/
",
        )
        .unwrap();
        fs::write(
            root.join("ok.rs"),
            "fn a() {}
fn b() {}
",
        )
        .unwrap();
        fs::write(
            root.join(".env"),
            "K=1
",
        )
        .unwrap();
        fs::create_dir(root.join("secret")).unwrap();
        fs::write(
            root.join("secret/k.rs"),
            "x
",
        )
        .unwrap();
        let rels = [
            "ok.rs",
            ".env",
            "secret/k.rs",
            ".git/config",
            "nope.rs",
            "../x",
        ];
        let loads = || crate::ts::IGNORE_LOADS.with(std::cell::Cell::get);
        let before = loads();
        let ctx = GuardCtx::new(root);
        let via_ctx: Vec<_> = rels.iter().map(|r| ctx.read(r).map(|f| f.sha256)).collect();
        assert_eq!(loads() - before, 1, "one ignore parse for the whole loop");
        let via_wrapper: Vec<_> = rels
            .iter()
            .map(|r| safe_read_source(root, r).map(|f| f.sha256))
            .collect();
        assert_eq!(via_ctx, via_wrapper);
        assert_eq!(via_ctx[0].as_ref().map(String::len), Ok(64));
        assert_eq!(via_ctx[1], Err(GuardReason::Excluded));
        assert_eq!(via_ctx[2], Err(GuardReason::Excluded));
        assert_eq!(via_ctx[3], Err(GuardReason::Excluded));
        assert_eq!(via_ctx[4], Err(GuardReason::Missing));
        assert_eq!(via_ctx[5], Err(GuardReason::PathEscape));
        assert_eq!(ctx.read("ok.rs").unwrap().total_lines(), 2);
    }

    #[test]
    fn explain_query_plan_read_queries_use_indexes_without_table_scans() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("code.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h1')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
             (1, 's1', 'alpha', 'function', 'fn alpha()', 1, 10, 20)",
            [],
        )
        .unwrap();
        for (label, sql) in [
            (
                "file_filtered_lookup",
                "SELECT s.id, s.name, s.kind, s.signature, f.path, s.line, s.end_line, s.scip
                 FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE s.name = 'alpha' AND f.path = 'src/a.rs' AND s.kind != 'module'
                 ORDER BY s.line LIMIT 10",
            ),
            (
                "bounded_outline",
                "SELECT s.name, s.kind, s.signature, s.line, s.end_line
                 FROM symbols s
                 WHERE s.file_id = 1 AND s.kind != 'module'
                 ORDER BY s.line LIMIT 150",
            ),
            (
                "enclosing_slice",
                "SELECT s.name, s.kind, s.signature, s.line, s.end_line
                 FROM symbols s
                 WHERE s.file_id = 1 AND s.kind != 'module' AND s.line <= 20 AND s.end_line >= 10
                 ORDER BY s.line LIMIT 20",
            ),
        ] {
            let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let lines: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let joined = lines.join("\n");
            assert!(
                lines.iter().any(|l| l.contains("SEARCH")),
                "{label}: expected SEARCH:\n{joined}"
            );
            assert!(
                !lines
                    .iter()
                    .any(|l| l.contains("SCAN files") || l.contains("SCAN symbols")),
                "{label}: unexpected table scan:\n{joined}"
            );
        }
    }

    #[test]
    fn markdown_outline_extracts_atx_headings_and_skips_fences() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let md = "\
# Overview
Intro text
## Architecture
```python
# Not a heading
## Also not a heading
```
~~~bash
# Tilde fence
~~~
### Details
body
# Appendix
end
";
        fs::write(root.join("SPEC.md"), md).unwrap();
        let db = root.join("graph.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS files (id INTEGER PRIMARY KEY, path TEXT UNIQUE, sha256 TEXT);").unwrap();
        drop(conn);

        let (payload, stats) = outline_bounded(&db, root, "SPEC.md", 50).unwrap();
        assert_eq!(payload["mode"], "markdown_headings");
        assert_eq!(payload["indexed"], false);
        assert_eq!(payload["total_symbols"], 4);
        assert_eq!(stats.mode, "markdown_headings");
        let syms = payload["symbols"].as_array().unwrap();
        assert_eq!(syms[0]["name"], "Overview");
        assert_eq!(syms[0]["kind"], "h1");
        assert_eq!(syms[0]["lines"], json!([1, 12]));
        assert_eq!(syms[1]["name"], "Architecture");
        assert_eq!(syms[1]["lines"], json!([3, 12]));
        assert_eq!(syms[2]["name"], "Details");
        assert_eq!(syms[2]["lines"], json!([11, 12]));
        assert_eq!(syms[3]["name"], "Appendix");
        assert_eq!(syms[3]["lines"], json!([13, 14]));

        let lines = markdown_outline_lines(root, "SPEC.md", 2).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].2, "Overview");

        // Short 1-2 char backtick/tilde lines must NOT act as fences hiding later headings.
        let md_short = "# Top\n`\n~\n``\n~~\n# Visible After Short Marks\n";
        fs::write(root.join("SHORT.md"), md_short).unwrap();
        let short_lines = markdown_outline_lines(root, "SHORT.md", 10).unwrap();
        assert_eq!(short_lines.len(), 2, "{short_lines:?}");
        assert_eq!(short_lines[1].2, "Visible After Short Marks");
    }

    #[test]
    fn markdown_outline_rejects_traversal_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = root.join("graph.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS files (id INTEGER PRIMARY KEY, path TEXT UNIQUE, sha256 TEXT);").unwrap();
        drop(conn);

        assert!(markdown_outline_lines(root, "../escape.md", 10).is_none());
        let (payload, _) = outline_bounded(&db, root, "missing.md", 10).unwrap();
        assert_eq!(payload["indexed"], false);
        assert_eq!(payload["symbols"], json!([]));
    }

    #[test]
    fn outline_batch_entries_reads_code_markdown_and_missing_in_one_call() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/a.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n",
        )
        .unwrap();
        fs::write(root.join("DOC.md"), "# Top\nIntro\n## Sub\nBody\n").unwrap();

        let db = root.join("graph.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT UNIQUE, sha256 TEXT);
             CREATE TABLE symbols (id INTEGER PRIMARY KEY, file_id INTEGER, name TEXT, kind TEXT, signature TEXT, line INTEGER, end_line INTEGER);
             INSERT INTO files (id, path, sha256) VALUES (1, 'src/a.rs', 'deadbeef');
             INSERT INTO symbols (file_id, name, kind, signature, line, end_line) VALUES
               (1, 'a', 'module', '', 1, 2),
               (1, 'tmp', 'other', '', 1, 1),
               (1, '   ', 'function', '', 1, 1),
               (1, 'alpha', 'function', 'pub fn alpha()', 1, 1),
               (1, 'beta', 'function', 'pub fn beta()', 2, 2);",
        )
        .unwrap();
        drop(conn);

        let targets = vec![
            "src/a.rs".to_string(),
            "DOC.md".to_string(),
            "missing.rs".to_string(),
        ];
        let (entries, stats) = outline_batch_entries(&db, root, &targets, 50).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].total_symbols, 2);
        assert_eq!(
            entries[0].lines,
            vec!["1-1 function alpha", "2-2 function beta"]
        );
        assert_eq!(entries[1].total_symbols, 2);
        assert_eq!(entries[1].lines, vec!["1-4 h1 Top", "3-4 h2 Sub"]);
        assert_eq!(entries[2].total_symbols, 0);
        assert!(entries[2].lines.is_empty());
        assert_eq!(stats.mode, "batch_outline");
        assert_eq!(stats.files_touched, 2);
        assert_eq!(stats.symbols_returned, 4);
        assert!(stats.fallback);
    }

    #[test]
    fn graph_read_threshold_250_compact_outline_and_guarded_unindexed_reads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();

        let mut medium = String::new();
        for i in 1..=200 {
            medium.push_str(&format!("def fn_{i}(): return {i}\n"));
        }
        fs::write(root.join("src/medium.py"), &medium).unwrap();
        fs::write(
            root.join("config/defaults.json"),
            "{\n  \"precision\": 2,\n  \"currency\": \"USD\"\n}\n",
        )
        .unwrap();
        fs::write(root.join(".footnoteignore"), "config/secret.json\n").unwrap();
        fs::write(root.join("config/secret.json"), "{\"token\":\"secret\"}\n").unwrap();
        fs::write(root.join(".git/config"), "[core]\n").unwrap();

        let db = root.join("graph.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(crate::SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
            [],
        )
        .unwrap();
        let sha = footnote_core::hash(medium.as_bytes());
        conn.execute(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/medium.py', ?1)",
            [&sha],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
             VALUES (1, 's1', 'fn_1', 'function', 'def fn_1()', 1, 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);

        // 1. 200-line indexed file reads inline as file_slice with compact outline and no verbose symbols array.
        let (med_val, med_stats) =
            graph_read(&db, root, "src/medium.py", ReadOptions::default()).unwrap();
        assert_eq!(med_val["mode"], "file_slice");
        assert_eq!(med_val["lines"], json!([1, 200]));
        assert!(med_val.get("symbols").is_none(), "{med_val}");
        assert_eq!(med_val["outline"], json!(["1-1 function fn_1"]));
        assert!(!med_stats.outline_first);

        // 2. Explicit slice on unindexed file reads guarded slice; excluded/.git paths refuse loudly.
        let (cfg_slice, _) = graph_read(
            &db,
            root,
            "config/defaults.json:1-3",
            ReadOptions::default(),
        )
        .unwrap();
        assert_eq!(cfg_slice["mode"], "slice");
        assert_eq!(cfg_slice["indexed"], false);
        assert_eq!(cfg_slice["lines"], json!([1, 3]));
        assert!(cfg_slice["body"].as_str().unwrap().contains("precision"));
        assert!(graph_read(&db, root, ".git/config:1-1", ReadOptions::default()).is_err());
        assert!(graph_read(&db, root, "config/secret.json:1-1", ReadOptions::default()).is_err());

        // 3. Unindexed whole file respects read_unindexed_files flag and refuses excluded paths.
        let (default_unidx, _) =
            graph_read(&db, root, "config/defaults.json", ReadOptions::default()).unwrap();
        assert_eq!(default_unidx["mode"], "fallback");

        let batch_opts = ReadOptions {
            read_unindexed_files: true,
            ..ReadOptions::default()
        };
        let (opt_unidx, _) = graph_read(&db, root, "config/defaults.json", batch_opts).unwrap();
        assert_eq!(opt_unidx["mode"], "file_slice");
        assert_eq!(opt_unidx["indexed"], false);
        assert!(opt_unidx["body"].as_str().unwrap().contains("USD"));
        assert!(graph_read(&db, root, "config/secret.json", batch_opts).is_err());

        // 4. Large unindexed Markdown file with read_unindexed_files gets outline_first headings.
        let mut big_md = String::from("# Big Spec\n\n## Details\n");
        for i in 1..=260 {
            big_md.push_str(&format!("detail line {i}\n"));
        }
        fs::write(root.join("BIG.md"), &big_md).unwrap();
        let (md_out, md_stats) = graph_read(&db, root, "BIG.md", batch_opts).unwrap();
        assert_eq!(md_out["mode"], "outline_first");
        assert_eq!(md_out["indexed"], false);
        assert!(md_out.get("body").is_none());
        assert_eq!(md_out["outline"][0], "1-263 h1 Big Spec");
        assert!(md_stats.outline_first);
    }

    #[test]
    fn symbol_lookup_attaches_bounded_inline_caller_snippets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".footnoteignore"), "src/secret.rs\n").unwrap();

        let target_src = "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n\npub fn same_caller() -> i32 {\n    compute(9)\n}\n";
        let cross_a_src =
            "// header\npub fn run_a() -> i32 {\n    let v = compute(1);\n    v + 2\n}\n";
        let cross_b_src = "// header b\npub fn run_b() -> i32 {\n    compute(2)\n}\n";
        let stale_src = "pub fn run_stale() -> i32 {\n    compute(3)\n}\n";
        let secret_src = "pub fn run_secret() -> i32 {\n    compute(4)\n}\n";

        fs::write(root.join("src/target.rs"), target_src).unwrap();
        fs::write(root.join("src/a_caller.rs"), cross_a_src).unwrap();
        fs::write(root.join("src/b_caller.rs"), cross_b_src).unwrap();
        fs::write(root.join("src/c_stale.rs"), stale_src).unwrap();
        fs::write(root.join("src/secret.rs"), secret_src).unwrap();

        let db = root.join("graph.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(crate::SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
            [],
        )
        .unwrap();

        for (id, path, src) in [
            (1, "src/target.rs", target_src),
            (2, "src/a_caller.rs", cross_a_src),
            (3, "src/b_caller.rs", cross_b_src),
            (4, "src/c_stale.rs", stale_src),
            (5, "src/secret.rs", secret_src),
        ] {
            let sha = footnote_core::hash(src.as_bytes());
            conn.execute(
                "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, ?3)",
                params![id, path, sha],
            )
            .unwrap();
        }
        // Make src/c_stale.rs stale on disk relative to the indexed SHA-256.
        fs::write(
            root.join("src/c_stale.rs"),
            "pub fn run_stale() -> i32 {\n    compute(99)\n}\n",
        )
        .unwrap();

        conn.execute_batch(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
               (1, 's1', 'compute', 'function', 'pub fn compute(x: i32) -> i32', 1, 1, 3),
               (2, 's2', 'same_caller', 'function', 'pub fn same_caller() -> i32', 1, 5, 7),
               (3, 's3', 'run_a', 'function', 'pub fn run_a() -> i32', 2, 2, 5),
               (4, 's4', 'run_b', 'function', 'pub fn run_b() -> i32', 3, 2, 4),
               (5, 's5', 'run_stale', 'function', 'pub fn run_stale() -> i32', 4, 1, 3),
               (6, 's6', 'run_secret', 'function', 'pub fn run_secret() -> i32', 5, 1, 3);
             INSERT INTO refs(symbol_id, caller_id, file_id, line, origin) VALUES
               (1, 2, 1, 6, 'resolved'),
               (1, 3, 2, 3, 'resolved'),
               (1, 4, 3, 3, 'resolved'),
               (1, 5, 4, 2, 'resolved'),
               (1, 6, 5, 2, 'resolved');",
        )
        .unwrap();
        drop(conn);

        // 1. Auto mode with BodyMode::Full attaches cross-file before same-file callers and skips stale/ignored files.
        let (auto_out, _) =
            lookup_with_stats(&db, root, "compute", ReadOptions::default()).unwrap();
        let callers = auto_out["symbols"][0]["callers"].as_array().unwrap();
        let with_snips: Vec<&Value> = callers
            .iter()
            .filter(|c| c.get("snippet").is_some())
            .collect();
        assert_eq!(with_snips.len(), 3, "{callers:?}");
        assert_eq!(with_snips[0]["path"], "src/a_caller.rs");
        assert!(
            with_snips[0]["snippet"]
                .as_str()
                .unwrap()
                .contains("compute(1)")
        );
        assert_eq!(with_snips[0]["snippet_lines"], json!([1, 5]));
        assert_eq!(with_snips[1]["path"], "src/b_caller.rs");
        assert_eq!(with_snips[2]["path"], "src/target.rs");
        assert!(
            !callers.iter().any(|c| {
                matches!(c["path"].as_str(), Some("src/c_stale.rs" | "src/secret.rs"))
                    && c.get("snippet").is_some()
            }),
            "stale and ignored callers must never receive inline snippets: {callers:?}"
        );

        // 2. Explicit opt-out suppresses snippets even with BodyMode::Full.
        let (opt_out, _) = lookup_with_stats(
            &db,
            root,
            "compute",
            ReadOptions {
                caller_snippets: Some(false),
                ..ReadOptions::default()
            },
        )
        .unwrap();
        assert!(
            opt_out["symbols"][0]["callers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c.get("snippet").is_none())
        );

        // 3. Explicit opt-in with BodyMode::None and strict byte + count caps works cleanly.
        let (opt_in, _) = lookup_with_stats(
            &db,
            root,
            "compute",
            ReadOptions {
                body: BodyMode::None,
                caller_snippets: Some(true),
                max_caller_snippets: 1,
                caller_context_lines: 0,
                max_caller_snippet_bytes: 40,
                ..ReadOptions::default()
            },
        )
        .unwrap();
        let callers_opt_in = opt_in["symbols"][0]["callers"].as_array().unwrap();
        assert_eq!(
            callers_opt_in
                .iter()
                .filter(|c| c.get("snippet").is_some())
                .count(),
            1
        );
        assert!(opt_in["symbols"][0].get("body").is_none());
    }

    /// A small JS project: `targetFn` in `src/math.js`, called from `src/use.js` and `src/more.js`.
    fn stamped_project(dir: &Path) -> (PathBuf, PathBuf) {
        let repo = dir.join("proj");
        let db = dir.join("code.db");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(
            repo.join("src/math.js"),
            "export function targetFn(x) { return x + 1; }\n",
        )
        .unwrap();
        for name in ["use", "more"] {
            fs::write(
                repo.join(format!("src/{name}.js")),
                format!(
                    "import {{ targetFn }} from './math.js';\nexport function {name}Caller() {{ return targetFn(2); }}\n"
                ),
            )
            .unwrap();
        }
        (repo, db)
    }

    fn guarded_reads() -> Vec<String> {
        GUARDED_READS.with_borrow_mut(std::mem::take)
    }

    fn no_caller_snippets() -> ReadOptions {
        ReadOptions {
            caller_snippets: Some(false),
            ..ReadOptions::default()
        }
    }

    #[test]
    fn unchanged_stamps_answer_without_reading_caller_files() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, db) = stamped_project(dir.path());
        // Written an hour before the build, so no stamp falls in the racy window.
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for name in ["math", "use", "more"] {
            File::options()
                .write(true)
                .open(repo.join(format!("src/{name}.js")))
                .unwrap()
                .set_modified(past)
                .unwrap();
        }
        crate::index_parser(&repo, &db).unwrap();

        guarded_reads();
        let (out, _) = lookup_with_stats(&db, &repo, "targetFn", no_caller_snippets()).unwrap();
        assert!(out.to_string().contains("src/use.js"), "{out}");
        assert_eq!(out["stale"], json!([]), "{out}");
        // Only the definition file, whose body is in the answer.
        assert_eq!(guarded_reads(), ["src/math.js"]);

        let looked = crate::lookup(&db, "targetFn", 10).unwrap();
        assert!(looked.to_string().contains("src/more.js"), "{looked}");
        assert_eq!(looked["stale"], json!([]), "{looked}");
        assert_eq!(guarded_reads(), Vec::<String>::new());

        // A caller edited later is hashed and reported.
        fs::write(repo.join("src/more.js"), "export function changed() {}\n").unwrap();
        let (out, _) = lookup_with_stats(&db, &repo, "targetFn", no_caller_snippets()).unwrap();
        assert_eq!(out["stale"], json!(["src/more.js"]), "{out}");
        assert_eq!(
            crate::lookup(&db, "targetFn", 10).unwrap()["stale"],
            json!(["src/more.js"])
        );
    }

    #[test]
    fn same_size_and_time_edit_in_the_racy_window_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, db) = stamped_project(dir.path());
        crate::index_parser(&repo, &db).unwrap();

        // Same length, same modification time: only the hash can tell, and the stamp is racy, so it is taken.
        let path = repo.join("src/use.js");
        let before = fs::metadata(&path).unwrap();
        let text = fs::read_to_string(&path)
            .unwrap()
            .replace("targetFn(2)", "targetFn(7)");
        assert_eq!(text.len() as u64, before.len());
        fs::write(&path, text).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!(
            (after.len(), crate::ts::mtime_ns(&after)),
            (before.len(), crate::ts::mtime_ns(&before))
        );

        let (out, _) = lookup_with_stats(&db, &repo, "targetFn", no_caller_snippets()).unwrap();
        assert_eq!(out["stale"], json!(["src/use.js"]), "{out}");
        let looked = crate::lookup(&db, "targetFn", 10).unwrap();
        assert_eq!(looked["stale"], json!(["src/use.js"]), "{looked}");
    }

    #[test]
    fn body_slice_caps_enforced_for_long_functions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let db = dir.path().join("code.db");
        fs::create_dir_all(repo.join("src")).unwrap();

        let mut long_fn = String::from("pub fn mega_fn(mut x: i64) -> i64 {\n");
        for i in 0..190 {
            long_fn.push_str(&format!("    x += {i};\n"));
        }
        long_fn.push_str("    x\n}\n");
        fs::write(repo.join("src/long.rs"), long_fn).unwrap();
        crate::index_parser(&repo, &db).unwrap();

        let (v, _) = graph_read(&db, &repo, "mega_fn", ReadOptions::default()).unwrap();
        let sym = &v["symbols"][0];
        assert_eq!(sym["body_cut_at"], 150, "{sym}");
        assert_eq!(sym["body"].as_str().unwrap().lines().count(), 150);

        let tight = ReadOptions {
            max_body_bytes: 128,
            ..ReadOptions::default()
        };
        let (v_tight, _) = graph_read(&db, &repo, "mega_fn", tight).unwrap();
        let sym_tight = &v_tight["symbols"][0];
        assert_eq!(sym_tight["body_truncated_bytes"], true, "{sym_tight}");
        assert!(sym_tight["body"].as_str().unwrap().len() <= 128);
    }

    #[test]
    fn normalize_rel_path_rejects_ads_trailing_dots_spaces_and_windows_devices() {
        for bad in [
            "foo:bar",
            "src/a.rs:stream",
            ".env.",
            "sub/.env /a",
            "dir./file.rs",
            "dir /file.rs",
            "CON",
            "src/nul.rs",
            "COM1.txt",
            "CON .txt",
            "lpt9",
        ] {
            assert_eq!(
                normalize_rel_path(bad),
                Err(GuardReason::PathEscape),
                "expected PathEscape for {bad:?}"
            );
        }
    }

    #[test]
    fn slice_guarded_text_zero_width_char_boundary_does_not_emit_stray_newline() {
        let slice = slice_guarded_text("abc\n🦀def", 1, 2, 10, 6);
        assert_eq!(slice.text, "abc");
        assert_eq!(slice.start_line, 1);
        assert_eq!(slice.end_line, 1);
        assert!(slice.truncated_bytes);
    }
}
