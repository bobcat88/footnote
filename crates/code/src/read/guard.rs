//! Path normalization, repository containment guards, and bounded source slicing.

use super::MAX_SOURCE_FILE_BYTES;
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// Bytes inspected for NUL bytes to detect binary files.
const BINARY_PROBE_BYTES: usize = 8192;

/// Why a live file read was refused by the repository containment guard.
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
pub fn is_git_segment(seg: &str) -> bool {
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
pub struct GuardCtx<'a> {
    root: &'a Path,
    canon_root: Option<PathBuf>,
    ig: ignore::gitignore::Gitignore,
}

impl<'a> GuardCtx<'a> {
    pub fn new(root: &'a Path) -> Self {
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
    pub(super) fn read_checked(
        checked: CheckedPath,
    ) -> std::result::Result<GuardedFile, GuardReason> {
        let (norm, buf) = Self::read_checked_bytes(checked)?;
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

    /// [`Self::read`] for legacy sources: the same path, size and binary guards on one read, with
    /// invalid UTF-8 replaced instead of refused.
    pub(crate) fn read_lossy(&self, rel_path: &str) -> std::result::Result<String, GuardReason> {
        let (_, buf) = Self::read_checked_bytes(self.check(rel_path)?)?;
        Ok(String::from_utf8(buf)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }

    /// The one guarded disk read behind [`Self::read_checked`] and [`Self::read_lossy`]: no-follow open,
    /// byte cap and NUL probe. Returns the normalized path and the raw bytes.
    fn read_checked_bytes(
        checked: CheckedPath,
    ) -> std::result::Result<(String, Vec<u8>), GuardReason> {
        let CheckedPath {
            norm,
            path: current,
            meta,
        } = checked;
        #[cfg(test)]
        GUARDED_READS.with_borrow_mut(|reads| reads.push(norm.clone()));
        let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
        footnote_core::state::open_regular_read(&current)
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
        Ok((norm, buf))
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
