//! A cap on whole-file `Read`s of large files the code graph does not index (#645, #549).
//!
//! Graph-first reads (#240) answer a whole-file `Read` of an indexed file with its outline. A log, a JSON dump, a generated
//! file or a CSV has no outline, so the same `Read` loads every line into context. This answers with the file's size,
//! its line count and a note on how to read part of it — never file content lines, so host `Read` deny rules are never
//! bypassed and credentials never enter the deny reason or transcript. Ignored paths (`.git/`, `.footnoteignore`, `.ignore`,
//! `.gitignore`, `.git/info/exclude`), files whose sampled edges trip `contains_secrets`, slices (`offset`/`limit`),
//! images, PDFs and notebooks, and files the user named pass through to the host. Transcript scanning streams with bounded
//! memory, and the hook never fails closed: any error passes the read.

use crate::run::{event_cwd, extract_path_arg, has_slice_args, tool_input_object};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
};

/// Lines at which a whole-file Read of a file outside the graph is answered with a summary instead of the file.
///
/// Measured across 385 recorded sessions (118 whole-file reads of never-indexed files, none above 64 KiB loaded or 1,000 lines, since `Read` itself cuts at 2,000 lines). The pre-registered
/// rule wants 20 caught reads, and the best candidate (500 lines or 32 KiB) catches 18, so the highest candidate ships:
/// the cap is the point where `Read`'s own window starts to cut. Lowering both to 500 lines and 32 KiB would have caught
/// 18 reads (0.9%), median 36 KiB saved each, 6% of them edited later; that needs a larger sample first.
pub(crate) const CAP_LINES: usize = 2000;
/// Bytes at which the same cap applies (see `CAP_LINES` for the measurement). 128 KiB is about 32,000 tokens.
pub(crate) const CAP_BYTES: u64 = 128 * 1024;

/// Bytes read from each end of a big file for binary/secret checks and line counting.
const EDGE: u64 = 64 * 1024;
/// Past this size the lines are not counted, so a huge log costs two small reads.
const COUNT_MAX: u64 = 64 * 1024 * 1024;
/// A transcript larger than this is not scanned for the user's prompts; the read then passes.
const TRANSCRIPT_MAX: u64 = 64 * 1024 * 1024;
/// Maximum single JSONL transcript line buffered while streaming (`TRANSCRIPT_LINE_MAX`), keeping peak RAM <= ~2 MiB.
const TRANSCRIPT_LINE_MAX: usize = 2 * 1024 * 1024;
/// Stream reader chunk size for transcript scanning.
const TRANSCRIPT_BUF: usize = 64 * 1024;
/// Maximum ignore file size loaded for rule matching.
const MAX_IGNORE_BYTES: u64 = 1024 * 1024;
/// `Read` / `read_file` handle these themselves (images, PDFs, notebooks, audio, video). Narrower than
/// `run::EXEMPT_READ_EXTENSIONS` on purpose: archives, executables and databases still get the size summary here.
const EXEMPT_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg", "pdf", "ipynb", "mp4", "webm", "mov",
    "mp3", "wav", "ogg", "flac",
];

struct FileCheck {
    lines: Option<usize>,
    has_secret: bool,
}

fn is_antigravity(event: &Value) -> bool {
    event.get("toolCall").is_some()
        || event.get("conversationId").is_some()
        || event.get("hookEventName").is_some()
        || event.get("workspacePaths").is_some()
}

/// The reason to deny a whole-file Claude Code `Read` or Antigravity `read_file`/`view_file`, or `None` to let it through.
/// Call it after the graph-first outline: an indexed file gets its outline, and only what the graph left gets this.
pub(crate) fn cap_instead(event: &Value) -> Option<String> {
    let input = tool_input_object(event)?;
    if has_slice_args(input) {
        return None;
    }
    let (_, path_buf) =
        extract_path_arg(event, input, &["file_path", "Path", "path", "AbsolutePath"])?;
    let cwd = event_cwd(event);
    let file = path_buf.as_path();
    let ext = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if EXEMPT_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    // Pure lexical `.git` check before touching metadata or ignore files.
    if file.components().any(is_git_component) {
        return None;
    }
    // Fast-path tiny non-symlink regular files before walking ancestor ignore rules:
    // under `CAP_LINES` bytes (2,000) they cannot hit `CAP_LINES` or `CAP_BYTES`.
    if let Ok(lm) = fs::symlink_metadata(file)
        && !footnote_core::is_link_meta(&lm)
        && lm.is_file()
        && lm.len() < CAP_BYTES
        && lm.len() < CAP_LINES as u64
    {
        return None;
    }
    // Check ignore rules before following symlinks or opening the file, so ignored/sensitive paths always pass to the host.
    if is_ignored_path(file, cwd) {
        return None;
    }
    let meta = fs::metadata(file).ok().filter(fs::Metadata::is_file)?;
    let size = meta.len();
    if size < CAP_BYTES && size < CAP_LINES as u64 {
        return None;
    }
    let mut sample = None;
    if size < CAP_BYTES {
        let check = inspect_file(file, size)?;
        if check.has_secret || check.lines? < CAP_LINES {
            return None;
        }
        sample = Some(check);
    }
    // The prompt is only in the transcript. Without it the hook cannot know the user named the file, so it lets it through.
    if user_named(event, file) != Some(false) {
        return None;
    }
    let check = match sample {
        Some(s) => s,
        None => inspect_file(file, size)?,
    };
    if check.has_secret {
        return None;
    }
    let counted = check.lines.map_or_else(
        || "more lines than Footnote counts".to_string(),
        |n| format!("{n} line{}", if n == 1 { "" } else { "s" }),
    );
    let hint = if is_antigravity(event) {
        "Read it again with StartLine and EndLine for the part you need, or search it with grep_search / run_command."
    } else {
        "Read it again with offset and limit for the part you need, or search it with Grep."
    };
    Some(format!(
        "{} is {} ({counted}), too big to load whole, and Footnote's code graph does not index it.\n{hint}",
        file.display(),
        human(size),
    ))
}

/// Whether `file` is inside `.git/` or matched by `.footnoteignore`, `.ignore`, `.gitignore`, or `.git/info/exclude`.
/// Checks both lexical and canonical paths so symlinks pointing into ignored locations cannot bypass the guard.
fn is_ignored_path(file: &Path, cwd: Option<&Path>) -> bool {
    let abs = std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf());
    if is_ignored_abs(&abs, cwd) {
        return true;
    }
    if let Ok(canon) = fs::canonicalize(file)
        && !same_path(&abs, &canon)
    {
        let canon_cwd = cwd.and_then(|c| fs::canonicalize(c).ok());
        if is_ignored_abs(&canon, canon_cwd.as_deref()) {
            return true;
        }
    }
    false
}

fn is_git_component(comp: Component<'_>) -> bool {
    matches!(comp, Component::Normal(name) if footnote_core::is_git_segment(&name.to_string_lossy()))
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a == b
            || footnote_core::path_map::normalize_path_key(&a.to_string_lossy())
                .eq_ignore_ascii_case(&footnote_core::path_map::normalize_path_key(
                    &b.to_string_lossy(),
                ))
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn build_single_ignore(dir: &Path, ignore_file: &Path) -> Option<Gitignore> {
    footnote_core::no_links(ignore_file).ok()?;
    let file = footnote_core::state::open_regular_read(ignore_file).ok()?;
    if file.metadata().ok()?.len() > MAX_IGNORE_BYTES {
        return None;
    }
    let mut raw = Vec::new();
    file.take(MAX_IGNORE_BYTES + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > MAX_IGNORE_BYTES {
        return None;
    }
    let mut builder = GitignoreBuilder::new(dir);
    let _ = builder.case_insensitive(cfg!(any(windows, target_os = "macos")));
    let source = Some(ignore_file.to_path_buf());
    for (i, raw_line) in raw.split(|&b| b == b'\n').enumerate() {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        let line = if i == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        let _ = builder.add_line(source.clone(), line);
    }
    builder.build().ok()
}

fn apply_ignore_rules(
    ig: &Gitignore,
    dir: &Path,
    abs: &Path,
    verdict: &mut Option<bool>,
    locked_by_parent_dir: &mut bool,
) {
    if *locked_by_parent_dir {
        return;
    }
    let Ok(below) = abs.strip_prefix(dir) else {
        return;
    };
    let m = ig.matched_path_or_any_parents(below, false);
    if m.is_ignore() {
        *verdict = Some(true);
        if let Some(parent_below) = below.parent().filter(|p| !p.as_os_str().is_empty())
            && ig
                .matched_path_or_any_parents(parent_below, true)
                .is_ignore()
        {
            *locked_by_parent_dir = true;
        }
    } else if m.is_whitelist() {
        *verdict = Some(false);
    }
}

fn read_small_git_pointer(path: &Path) -> Option<String> {
    footnote_core::no_links(path).ok()?;
    let f = footnote_core::state::open_regular_read(path).ok()?;
    if f.metadata().ok()?.len() > 4096 {
        return None;
    }
    let mut raw = Vec::new();
    f.take(4097).read_to_end(&mut raw).ok()?;
    if raw.len() > 4096 {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn resolve_git_ref_path(base: &Path, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let joined = base.join(trimmed);
    footnote_core::no_links(&joined).ok()?;
    let canon = fs::canonicalize(&joined).ok()?;
    footnote_core::no_links(&canon).ok()?;
    Some(canon)
}

fn resolve_git_excludes(root: &Path) -> Vec<PathBuf> {
    let dot_git = root.join(".git");
    if footnote_core::no_links(&dot_git).is_err() {
        return Vec::new();
    }
    let Ok(meta) = fs::symlink_metadata(&dot_git) else {
        return Vec::new();
    };
    if meta.is_dir() {
        let exclude = dot_git.join("info").join("exclude");
        return if footnote_core::no_links(&exclude).is_ok() {
            vec![exclude]
        } else {
            Vec::new()
        };
    }
    if !meta.is_file() {
        return Vec::new();
    }
    let Some(text) = read_small_git_pointer(&dot_git) else {
        return Vec::new();
    };
    let Some(rel_gitdir) = text.trim().strip_prefix("gitdir:") else {
        return Vec::new();
    };
    let Some(gitdir) = resolve_git_ref_path(root, rel_gitdir) else {
        return Vec::new();
    };
    let Some(common_text) = read_small_git_pointer(&gitdir.join("commondir")) else {
        return Vec::new();
    };
    let Some(common_dir) = resolve_git_ref_path(&gitdir, &common_text) else {
        return Vec::new();
    };
    if common_dir.file_name() != Some(std::ffi::OsStr::new(".git")) || !common_dir.is_dir() {
        return Vec::new();
    }
    // Verify `gitdir` sits strictly inside `<main_root>/.git/worktrees/`.
    let worktrees_dir = common_dir.join("worktrees");
    if footnote_core::no_links(&worktrees_dir).is_err() {
        return Vec::new();
    }
    let (Ok(canon_gitdir), Ok(canon_worktrees)) =
        (fs::canonicalize(&gitdir), fs::canonicalize(&worktrees_dir))
    else {
        return Vec::new();
    };
    if !canon_gitdir.starts_with(&canon_worktrees) || canon_gitdir == canon_worktrees {
        return Vec::new();
    }
    // Verify `<gitdir>/gitdir` points back to `<root>/.git`.
    let Some(back_text) = read_small_git_pointer(&gitdir.join("gitdir")) else {
        return Vec::new();
    };
    let Some(back_path) = resolve_git_ref_path(&gitdir, &back_text) else {
        return Vec::new();
    };
    let (Ok(canon_back), Ok(canon_dot_git)) =
        (fs::canonicalize(&back_path), fs::canonicalize(&dot_git))
    else {
        return Vec::new();
    };
    if canon_back != canon_dot_git {
        return Vec::new();
    }
    let mut out = Vec::new();
    for exclude in [
        common_dir.join("info").join("exclude"),
        gitdir.join("info").join("exclude"),
    ] {
        if footnote_core::no_links(&exclude).is_ok() {
            out.push(exclude);
        }
    }
    out
}

fn is_ignored_abs(abs: &Path, cwd: Option<&Path>) -> bool {
    if abs.components().any(is_git_component) {
        return true;
    }
    let Some(folder) = abs.parent() else {
        return false;
    };
    let mut levels: Vec<&Path> = folder.ancestors().collect();
    levels.reverse();

    // `.footnoteignore` has highest precedence across all ancestor folders.
    let mut by_footnote: Option<bool> = None;
    let mut footnote_locked = false;
    for &dir in &levels {
        if let Some(ig) = build_single_ignore(dir, &dir.join(".footnoteignore")) {
            apply_ignore_rules(&ig, dir, abs, &mut by_footnote, &mut footnote_locked);
        }
    }
    if by_footnote == Some(true) {
        return true;
    }

    // Scope `.git/info/exclude`, `.gitignore`, and `.ignore` to the deepest git repo root (or `cwd` outside git).
    let git_root_idx = levels.iter().rposition(|dir| dir.join(".git").exists());
    let start_idx = if let Some(idx) = git_root_idx {
        idx
    } else if let Some(c) = cwd {
        let c_abs = std::path::absolute(c).unwrap_or_else(|_| c.to_path_buf());
        if abs == c_abs || abs.starts_with(&c_abs) {
            levels
                .iter()
                .position(|&d| same_path(d, &c_abs))
                .unwrap_or(0)
        } else {
            0
        }
    } else {
        0
    };

    let mut by_ignore: Option<bool> = None;
    let mut ignore_locked = false;
    let mut by_gitignore: Option<bool> = None;
    let mut gitignore_locked = false;

    for (offset, &dir) in levels[start_idx..].iter().enumerate() {
        if Some(start_idx + offset) == git_root_idx {
            for exclude in resolve_git_excludes(dir) {
                if let Some(ig) = build_single_ignore(dir, &exclude) {
                    apply_ignore_rules(&ig, dir, abs, &mut by_gitignore, &mut gitignore_locked);
                }
            }
        }
        if let Some(ig) = build_single_ignore(dir, &dir.join(".gitignore")) {
            apply_ignore_rules(&ig, dir, abs, &mut by_gitignore, &mut gitignore_locked);
        }
        if let Some(ig) = build_single_ignore(dir, &dir.join(".ignore")) {
            apply_ignore_rules(&ig, dir, abs, &mut by_ignore, &mut ignore_locked);
        }
    }

    by_ignore.or(by_gitignore).unwrap_or(false)
}

/// Whether the session's transcript holds a prompt that names this file (its path or its file name) or an attachment of
/// it. `None` when that cannot be told (no transcript, unreadable, too large).
fn user_named(event: &Value, file: &Path) -> Option<bool> {
    let want = normal(&file.to_string_lossy());
    let base = want.rsplit('/').next().filter(|b| !b.is_empty())?;
    if let Some(last_input) = event["lastUserInput"].as_str() {
        let folded = normal(last_input);
        if folded.contains(&want) || folded.contains(base) {
            return Some(true);
        }
    }
    let transcript = event["transcript_path"]
        .as_str()
        .or_else(|| event["transcriptPath"].as_str())
        .filter(|s| !s.is_empty())
        .map(Path::new)?;
    footnote_core::no_links(transcript).ok()?;
    let file_handle = footnote_core::state::open_regular_read(transcript).ok()?;
    if file_handle.metadata().ok()?.len() > TRANSCRIPT_MAX {
        return None;
    }
    let mut reader = BufReader::with_capacity(TRANSCRIPT_BUF, file_handle.take(TRANSCRIPT_MAX + 1));
    let mut total_read = 0u64;
    let mut buf = Vec::with_capacity(4096);
    let plain =
        base.is_ascii() && !base.contains(['"', '\\']) && !base.chars().any(char::is_control);
    let base_bytes = base.as_bytes();

    loop {
        let status = read_bounded_line(
            &mut reader,
            &mut buf,
            TRANSCRIPT_LINE_MAX,
            &mut total_read,
            TRANSCRIPT_MAX,
        )?;
        match status {
            BoundedLine::Eof => return Some(false),
            BoundedLine::TooLong => return None,
            BoundedLine::Line => {}
        }
        if buf.is_empty() {
            continue;
        }
        if !plain || contains_ascii_case_insensitive(&buf, base_bytes) {
            let line = String::from_utf8_lossy(&buf);
            if let Ok(row) = serde_json::from_str::<Value>(&line) {
                let named = match row["type"].as_str() {
                    Some("user") if row["isMeta"] != true => {
                        prompt_text(&row["message"]["content"]).is_some_and(|t| {
                            let t = normal(&t);
                            t.contains(&want) || t.contains(base)
                        })
                    }
                    Some("USER_INPUT") => row["content"].as_str().is_some_and(|t| {
                        let t = normal(t);
                        t.contains(&want) || t.contains(base)
                    }),
                    Some("attachment") if row["attachment"]["type"] == "file" => {
                        let a = &row["attachment"];
                        [&a["filename"], &a["content"]["file"]["filePath"]]
                            .iter()
                            .filter_map(|v| v.as_str())
                            .any(|name| normal(name) == want)
                    }
                    _ => false,
                };
                if named {
                    return Some(true);
                }
            }
        }
        if buf.capacity() > 256 * 1024 {
            buf.clear();
            buf.shrink_to(TRANSCRIPT_BUF);
        }
    }
}

enum BoundedLine {
    Eof,
    Line,
    TooLong,
}

fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_line: usize,
    total_read: &mut u64,
    max_total: u64,
) -> Option<BoundedLine> {
    buf.clear();
    loop {
        let avail = reader.fill_buf().ok()?;
        if avail.is_empty() {
            return Some(if buf.is_empty() {
                BoundedLine::Eof
            } else {
                BoundedLine::Line
            });
        }
        if let Some(nl) = memchr::memchr(b'\n', avail) {
            let take = nl + 1;
            *total_read = total_read.saturating_add(take as u64);
            if *total_read > max_total || buf.len().saturating_add(nl) > max_line {
                reader.consume(take);
                return Some(BoundedLine::TooLong);
            }
            buf.extend_from_slice(&avail[..nl]);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            reader.consume(take);
            return Some(BoundedLine::Line);
        }
        let len = avail.len();
        *total_read = total_read.saturating_add(len as u64);
        if *total_read > max_total || buf.len().saturating_add(len) > max_line {
            reader.consume(len);
            return Some(BoundedLine::TooLong);
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let Some((&first, rest)) = needle_lower.split_first() else {
        return true;
    };
    if haystack.len() < needle_lower.len() {
        return false;
    }
    let upper = first.to_ascii_uppercase();
    let limit = haystack.len() - needle_lower.len() + 1;
    let mut i = 0;
    while i < limit {
        let found = if upper != first {
            memchr::memchr2(first, upper, &haystack[i..limit])
        } else {
            memchr::memchr(first, &haystack[i..limit])
        };
        let Some(off) = found else {
            return false;
        };
        let pos = i + off;
        if haystack[pos + 1..pos + 1 + rest.len()].eq_ignore_ascii_case(rest) {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// The text a user typed in one transcript message; `None` for a tool result.
fn prompt_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            if blocks.iter().any(|b| b["type"] == "tool_result") {
                return None;
            }
            Some(
                blocks
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
        _ => None,
    }
}

fn normal(s: &str) -> String {
    s.replace('\\', "/").to_lowercase()
}

fn is_binary_prefix(b: &[u8]) -> bool {
    b[..b.len().min(8192)].contains(&0)
}

/// Line count and edge secret detection. A file <= 128 KiB is read whole (bounded to 128 KiB); a larger one checks
/// 64 KiB from each end for binary bytes / secret patterns and counts lines in one pass unless huge. `None` for a
/// binary file (`Read` answers those itself) or an I/O error.
fn inspect_file(path: &Path, size: u64) -> Option<FileCheck> {
    footnote_core::no_links(path).ok()?;
    let mut file = footnote_core::state::open_regular_read(path).ok()?;
    if file.metadata().ok()?.len() != size {
        return None;
    }
    if size <= 2 * EDGE {
        let mut buf = Vec::new();
        file.take(2 * EDGE + 1).read_to_end(&mut buf).ok()?;
        if buf.len() as u64 > 2 * EDGE || is_binary_prefix(&buf) {
            return None;
        }
        let lines = if buf.is_empty() {
            0
        } else {
            buf.iter().filter(|&&b| b == b'\n').count() + usize::from(buf.last() != Some(&b'\n'))
        };
        let has_secret = crate::run::contains_secrets(&String::from_utf8_lossy(&buf));
        return Some(FileCheck {
            lines: Some(lines),
            has_secret,
        });
    }
    let mut head = vec![0; EDGE as usize];
    file.read_exact(&mut head).ok()?;
    if is_binary_prefix(&head) {
        return None;
    }
    let mut tail = vec![0; EDGE as usize];
    file.seek(SeekFrom::Start(size - EDGE)).ok()?;
    file.read_exact(&mut tail).ok()?;
    let has_secret = crate::run::contains_secrets(&String::from_utf8_lossy(&head))
        || crate::run::contains_secrets(&String::from_utf8_lossy(&tail));
    if has_secret {
        return Some(FileCheck {
            lines: None,
            has_secret: true,
        });
    }
    let lines = (size <= COUNT_MAX)
        .then(|| {
            file.seek(SeekFrom::Start(0)).ok()?;
            count_lines(&mut file, tail.last() != Some(&b'\n'))
        })
        .flatten();
    Some(FileCheck {
        lines,
        has_secret: false,
    })
}

/// Newlines in the file, plus one when the last line has none.
fn count_lines(file: &mut File, unterminated: bool) -> Option<usize> {
    let mut limited = file.take(COUNT_MAX + 1);
    let mut buf = vec![0; 1 << 20];
    let mut n = 0;
    loop {
        let read = limited.read(&mut buf).ok()?;
        if read == 0 {
            if limited.limit() == 0 {
                return None;
            }
            return Some(n + usize::from(unterminated));
        }
        n += buf[..read].iter().filter(|&&b| b == b'\n').count();
    }
}

fn human(bytes: u64) -> String {
    const MIB: u64 = 1 << 20;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A project folder with a transcript that holds the given user rows, and a hook event reading `name` from it.
    struct Fixture {
        dir: tempfile::TempDir,
        rows: Vec<Value>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                rows: vec![],
            }
        }
        fn file(&self, name: &str, content: &[u8]) -> String {
            let path = self.dir.path().join(name);
            fs::write(&path, content).unwrap();
            path.to_string_lossy().into_owned()
        }
        fn prompt(mut self, text: &str) -> Self {
            self.rows
                .push(json!({"type": "user", "message": {"role": "user", "content": text}}));
            self
        }
        fn attach(mut self, path: &str) -> Self {
            self.rows.push(json!({"type": "attachment",
                "attachment": {"type": "file", "filename": path, "content": {"type": "text", "file": {"filePath": path}}}}));
            self
        }
        fn event(&self, input: Value) -> Value {
            let transcript = self.dir.path().join("session.jsonl");
            let body: Vec<String> = self.rows.iter().map(Value::to_string).collect();
            fs::write(&transcript, body.join("\n")).unwrap();
            json!({"hook_event_name": "PreToolUse", "tool_name": "Read",
                "transcript_path": transcript, "tool_input": input})
        }
    }

    fn numbered_lines(n: usize) -> Vec<u8> {
        (1..=n)
            .map(|i| format!("row {i}\n"))
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn a_long_unindexed_file_gets_its_size_edges_and_a_note() {
        let f = Fixture::new();
        let path = f.file("run.log", &numbered_lines(2500));
        let reason = cap_instead(&f.event(json!({"file_path": path}))).unwrap();
        assert!(reason.contains("2500 lines"), "{reason}");
        assert!(reason.contains("KiB"), "{reason}");
        assert!(!reason.contains("row 1"), "{reason}");
        assert!(!reason.contains("row 2500"), "{reason}");
        assert!(!reason.contains("First lines"), "{reason}");
        assert!(!reason.contains("Last lines"), "{reason}");
        assert!(
            reason.contains("offset and limit") && reason.contains("Grep"),
            "{reason}"
        );
    }

    #[test]
    fn a_wide_file_is_capped_on_bytes_and_a_huge_one_is_sampled_by_its_ends() {
        let f = Fixture::new();
        let wide = f.file("dump.json", &vec![b'x'; 200 * 1024]);
        let reason = cap_instead(&f.event(json!({"file_path": wide}))).unwrap();
        assert!(reason.contains("200.0 KiB (1 line)"), "{reason}");
        assert!(!reason.contains("xxxx"), "{reason}");
        // Three MiB of short lines: counted by one pass without exposing file content lines.
        let huge = f.file("big.csv", &numbered_lines(400_000));
        let reason = cap_instead(&f.event(json!({"file_path": huge}))).unwrap();
        assert!(reason.contains("400000 lines"), "{reason}");
        assert!(!reason.contains("row 1"), "{reason}");
        assert!(!reason.contains("row 400000"), "{reason}");
        assert!(!reason.contains("First lines"), "{reason}");
        assert!(!reason.contains("Last lines"), "{reason}");
    }

    #[test]
    fn a_file_under_both_limits_passes_through() {
        let f = Fixture::new();
        let path = f.file("small.log", &numbered_lines(1999));
        assert_eq!(cap_instead(&f.event(json!({"file_path": path}))), None);
        let missing = f
            .dir
            .path()
            .join("missing.log")
            .to_string_lossy()
            .into_owned();
        assert_eq!(cap_instead(&f.event(json!({"file_path": missing}))), None);
    }

    #[test]
    fn a_slice_passes_through() {
        let f = Fixture::new();
        let path = f.file("run.log", &numbered_lines(2500));
        for extra in [json!({"offset": 10}), json!({"limit": 100})] {
            let mut input = json!({"file_path": path});
            input
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert_eq!(cap_instead(&f.event(input)), None);
        }
    }

    #[test]
    fn images_pdfs_and_notebooks_are_exempt() {
        let f = Fixture::new();
        for name in ["shot.png", "photo.JPG", "paper.pdf", "analysis.ipynb"] {
            let path = f.file(name, &numbered_lines(2500));
            assert_eq!(
                cap_instead(&f.event(json!({"file_path": path}))),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn a_file_the_user_named_in_a_prompt_is_exempt() {
        let f = Fixture::new().prompt("Please read Build.LOG and tell me why it failed");
        let named = f.file("build.log", &numbered_lines(2500));
        let other = f.file("other.log", &numbered_lines(2500));
        assert_eq!(cap_instead(&f.event(json!({"file_path": named}))), None);
        assert!(cap_instead(&f.event(json!({"file_path": other}))).is_some());
        // The full path counts too, in either slash style.
        let f = Fixture::new();
        let path = f.file("trace.log", &numbered_lines(2500));
        let f = f.prompt(&format!("look at {}", path.replace('\\', "/")));
        assert_eq!(cap_instead(&f.event(json!({"file_path": path}))), None);
    }

    #[test]
    fn an_attached_file_is_exempt() {
        let f = Fixture::new();
        let path = f.file("data.csv", &numbered_lines(2500));
        let other = f.file("rows.csv", &numbered_lines(2500));
        let f = f.attach(&path);
        assert_eq!(cap_instead(&f.event(json!({"file_path": path}))), None);
        assert!(cap_instead(&f.event(json!({"file_path": other}))).is_some());
    }

    #[test]
    fn git_component_catches_windows_aliases() {
        for path in [
            "repo/.git/config",
            "repo/.GIT/HEAD",
            "repo/GIT~1/config",
            "repo/.git./config",
            "repo/.git /config",
            "repo/.git::$DATA/config",
        ] {
            assert!(
                Path::new(path).components().any(is_git_component),
                "expected git alias to match: {path}"
            );
        }
        assert!(
            !Path::new("repo/.github/workflows/ci.yml")
                .components()
                .any(is_git_component)
        );
    }

    #[test]
    fn build_single_ignore_skips_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let ok_ignore = dir.path().join(".ignore");
        fs::write(&ok_ignore, "*.secret\n").unwrap();
        let ig = build_single_ignore(dir.path(), &ok_ignore).unwrap();
        assert!(ig.matched(dir.path().join("a.secret"), false).is_ignore());

        let big_ignore = dir.path().join(".gitignore");
        fs::write(&big_ignore, vec![b'#'; MAX_IGNORE_BYTES as usize + 1]).unwrap();
        assert!(build_single_ignore(dir.path(), &big_ignore).is_none());
    }

    #[test]
    fn a_tool_result_that_mentions_the_file_does_not_exempt_it() {
        let mut f = Fixture::new();
        let path = f.file("noisy.log", &numbered_lines(2500));
        f.rows.push(
            json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t", "content": "noisy.log is 2500 lines"}]}}),
        );
        assert!(cap_instead(&f.event(json!({"file_path": path}))).is_some());
    }

    #[test]
    fn without_a_readable_transcript_the_read_passes() {
        let f = Fixture::new();
        let path = f.file("run.log", &numbered_lines(2500));
        let mut event = f.event(json!({"file_path": path}));
        event["transcript_path"] = json!(f.dir.path().join("gone.jsonl"));
        assert_eq!(cap_instead(&event), None);
        event.as_object_mut().unwrap().remove("transcript_path");
        assert_eq!(cap_instead(&event), None);
    }

    #[test]
    fn a_binary_file_passes_through() {
        let f = Fixture::new();
        let path = f.file("blob.bin", &vec![0u8; 300 * 1024]);
        assert_eq!(cap_instead(&f.event(json!({"file_path": path}))), None);
    }

    #[test]
    fn antigravity_read_file_caps_huge_unindexed_files_and_respects_slices_and_user_prompts() {
        let f = Fixture::new();
        let path = f.file("server.log", &numbered_lines(2500));
        let transcript = f.dir.path().join("agy-transcript.jsonl");
        fs::write(
            &transcript,
            json!({"type": "USER_INPUT", "content": "Check why the deployment failed"}).to_string(),
        )
        .unwrap();

        let agy_event = |args: Value, last_input: &str| {
            json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-agy-1",
                "transcriptPath": transcript,
                "lastUserInput": last_input,
                "toolCall": {
                    "id": "t1",
                    "name": "read_file",
                    "args": args,
                }
            })
        };

        // Whole-file read of huge unindexed file gets Antigravity StartLine/EndLine guidance.
        let reason = cap_instead(&agy_event(json!({"Path": path}), "Check why it failed")).unwrap();
        assert!(reason.contains("2500 lines"), "{reason}");
        assert!(reason.contains("StartLine and EndLine"), "{reason}");
        assert!(!reason.contains("offset and limit"), "{reason}");

        // Explicit StartLine or EndLine slice always passes through.
        assert_eq!(
            cap_instead(&agy_event(
                json!({"Path": path, "StartLine": 1, "EndLine": 100}),
                "Check why it failed",
            )),
            None
        );

        // Named in lastUserInput passes through.
        assert_eq!(
            cap_instead(&agy_event(
                json!({"Path": path}),
                "Please inspect server.log completely",
            )),
            None
        );

        // Named in Antigravity transcript USER_INPUT row passes through.
        let transcript_named = f.dir.path().join("agy-named.jsonl");
        fs::write(
            &transcript_named,
            json!({"type": "USER_INPUT", "content": "Look at server.log"}).to_string(),
        )
        .unwrap();
        let ev_named = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-agy-1",
            "transcriptPath": transcript_named,
            "toolCall": {"name": "read_file", "args": {"Path": path}}
        });
        assert_eq!(cap_instead(&ev_named), None);

        // Missing transcript fails open.
        let ev_no_tx = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-agy-1",
            "toolCall": {"name": "read_file", "args": {"Path": path}}
        });
        assert_eq!(cap_instead(&ev_no_tx), None);
    }

    #[test]
    fn a_large_file_with_secrets_in_head_or_tail_is_not_capped_or_leaked() {
        let f = Fixture::new();
        // 1) Under 128 KiB but >= 2000 lines with a secret line -> must pass through (never leak or pre-empt host Read rules).
        let mut small_secret = b"AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\n".to_vec();
        small_secret.extend_from_slice(&numbered_lines(2200));
        assert!((small_secret.len() as u64) < CAP_BYTES);
        let p_small = f.file("env_dump.log", &small_secret);
        assert_eq!(cap_instead(&f.event(json!({"file_path": p_small}))), None);

        // 2) Over 128 KiB with a secret in the first 64 KiB -> must pass through.
        let mut head_secret = b"token=ghp_1234567890abcdef1234567890abcdef\n".to_vec();
        head_secret.resize(200 * 1024, b'a');
        let p_head = f.file("head_secret.log", &head_secret);
        assert_eq!(cap_instead(&f.event(json!({"file_path": p_head}))), None);

        // 3) Over 128 KiB with a secret in the last 64 KiB -> must pass through.
        let mut tail_secret = vec![b'b'; 200 * 1024];
        tail_secret.extend_from_slice(b"\nAuthorization: Bearer sk-ant-secret1234567890abcdef\n");
        let p_tail = f.file("tail_secret.log", &tail_secret);
        assert_eq!(cap_instead(&f.event(json!({"file_path": p_tail}))), None);
    }

    #[test]
    fn an_ignored_path_is_not_sampled() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let repo = outer.join("repo");
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::create_dir_all(repo.join("secrets")).unwrap();
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::create_dir_all(repo.join("normal")).unwrap();

        // Parent folder outside repo ignores `normal/`, which must NOT leak past repo's `.git` root.
        fs::write(outer.join(".gitignore"), "normal/\n").unwrap();
        fs::write(repo.join(".footnoteignore"), "private.dump\n").unwrap();
        fs::write(repo.join(".gitignore"), "secrets/\n*.gitignored\n").unwrap();
        fs::write(repo.join(".ignore"), "scratch.log\n!override.gitignored\n").unwrap();
        fs::write(repo.join(".git/info/exclude"), "local_only.log\n").unwrap();
        // Whitelist inside an ignored dir in `.gitignore` must not resurrect files in that dir.
        fs::write(repo.join("secrets/.gitignore"), "!kept.log\n").unwrap();

        let big = numbered_lines(2500);
        let p_footnote = repo.join("private.dump");
        let p_gitignored = repo.join("sub/app.gitignored");
        let p_secret_dir = repo.join("secrets/kept.log");
        let p_dot_ignore = repo.join("scratch.log");
        let p_git_exclude = repo.join("local_only.log");
        let p_git_internal = repo.join(".git/packed.log");
        let p_ignore_whitelist = repo.join("override.gitignored");
        let p_control = repo.join("normal/allowed.log");
        for p in [
            &p_footnote,
            &p_gitignored,
            &p_secret_dir,
            &p_dot_ignore,
            &p_git_exclude,
            &p_git_internal,
            &p_ignore_whitelist,
            &p_control,
        ] {
            fs::write(p, &big).unwrap();
        }

        let transcript = tmp.path().join("session.jsonl");
        fs::write(
            &transcript,
            json!({"type": "user", "message": {"role": "user", "content": "summarize repo"}})
                .to_string(),
        )
        .unwrap();
        let ev = |p: &Path| {
            json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "Read",
                "cwd": repo,
                "transcript_path": transcript,
                "tool_input": {"file_path": p},
            })
        };

        for ignored in [
            &p_footnote,
            &p_gitignored,
            &p_secret_dir,
            &p_dot_ignore,
            &p_git_exclude,
            &p_git_internal,
        ] {
            assert_eq!(cap_instead(&ev(ignored)), None, "should skip {ignored:?}");
        }

        // Symlink inside non-ignored dir pointing into an ignored folder is also skipped when OS allows symlinks.
        let sym = repo.join("normal/alias.log");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&p_secret_dir, &sym).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&p_secret_dir, &sym).is_ok();
        if linked {
            assert_eq!(cap_instead(&ev(&sym)), None);
        }

        // `.ignore` negation overrides `.gitignore`, and outer `.gitignore` stops at `.git` root.
        assert!(cap_instead(&ev(&p_ignore_whitelist)).is_some());
        let reason = cap_instead(&ev(&p_control)).unwrap();
        assert!(reason.contains("2500 lines"), "{reason}");
        assert!(!reason.contains("row 1"), "{reason}");
    }

    #[test]
    fn streaming_transcript_scan_handles_large_transcripts_and_oversized_lines() {
        let f = Fixture::new();
        let ascii_log = f.file("late.log", &numbered_lines(2500));
        let non_ascii_log = f.file("café.log", &numbered_lines(2500));

        // 1) > 4 MiB transcript across many JSONL rows with the prompt naming the file at the very end.
        let large_tx = f.dir.path().join("large.jsonl");
        {
            use std::io::Write;
            let mut out = File::create(&large_tx).unwrap();
            let filler = json!({
                "type": "assistant",
                "message": {"role": "assistant", "content": "x".repeat(4000)}
            })
            .to_string();
            for _ in 0..1100 {
                writeln!(out, "{filler}").unwrap();
            }
            writeln!(
                out,
                "{}",
                json!({"type": "user", "message": {"role": "user", "content": "Please check late.log and CAFÉ.log"}})
            )
            .unwrap();
        }
        assert!(fs::metadata(&large_tx).unwrap().len() > 4 * 1024 * 1024);

        let ev_late = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Read",
            "transcript_path": large_tx,
            "tool_input": {"file_path": ascii_log}
        });
        assert_eq!(cap_instead(&ev_late), None);

        // Non-ASCII case-insensitive match in user prompt also exempts the file.
        let ev_non_ascii = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Read",
            "transcript_path": large_tx,
            "tool_input": {"file_path": non_ascii_log}
        });
        assert_eq!(cap_instead(&ev_non_ascii), None);

        // Other file not named in the > 4 MiB transcript is still capped cleanly.
        let other = f.file("other_late.log", &numbered_lines(2500));
        let ev_other = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Read",
            "transcript_path": large_tx,
            "tool_input": {"file_path": other}
        });
        assert!(cap_instead(&ev_other).is_some());

        // 2) Single > 2 MiB JSONL line fails open cleanly without buffering unbounded memory.
        let huge_line_tx = f.dir.path().join("huge-line.jsonl");
        let giant_row = json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": "y".repeat(TRANSCRIPT_LINE_MAX + 64)}
        })
        .to_string();
        fs::write(&huge_line_tx, format!("{giant_row}\n")).unwrap();
        let ev_huge_line = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Read",
            "transcript_path": huge_line_tx,
            "tool_input": {"file_path": other}
        });
        assert_eq!(cap_instead(&ev_huge_line), None);
    }

    fn make_dir_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("run mklink /J");
            assert!(status.success(), "mklink /J failed: {status}");
        }
    }

    #[test]
    fn resolve_git_excludes_rejects_forged_worktree_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        fs::create_dir_all(main_repo.join(".git/info")).unwrap();
        fs::create_dir_all(main_repo.join(".git/worktrees/wt1/info")).unwrap();
        fs::write(main_repo.join(".git/info/exclude"), "common.log\n").unwrap();
        fs::write(
            main_repo.join(".git/worktrees/wt1/info/exclude"),
            "wt.log\n",
        )
        .unwrap();

        // 1. Legitimate linked worktree resolves both excludes.
        let wt1_root = tmp.path().join("wt1");
        let wt1_git = main_repo.join(".git/worktrees/wt1");
        fs::create_dir_all(&wt1_root).unwrap();
        fs::write(
            wt1_root.join(".git"),
            format!("gitdir: {}\n", wt1_git.display()),
        )
        .unwrap();
        fs::write(wt1_git.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt1_git.join("gitdir"),
            format!("{}\n", wt1_root.join(".git").display()),
        )
        .unwrap();
        assert_eq!(resolve_git_excludes(&wt1_root).len(), 2);

        // 2. Forged `.git` -> `./.gd` outside `<main_root>/.git/worktrees/`.
        let forged_local = tmp.path().join("forged-local");
        let forged_gd = forged_local.join(".gd");
        fs::create_dir_all(forged_gd.join("info")).unwrap();
        fs::write(forged_local.join(".git"), "gitdir: ./.gd\n").unwrap();
        fs::write(
            forged_gd.join("commondir"),
            format!("{}\n", main_repo.join(".git").display()),
        )
        .unwrap();
        fs::write(
            forged_gd.join("gitdir"),
            format!("{}\n", forged_local.join(".git").display()),
        )
        .unwrap();
        assert!(
            resolve_git_excludes(&forged_local).is_empty(),
            "git_dir outside <main_root>/.git/worktrees/ must be rejected"
        );

        // 3. Missing or mismatched `<git_dir>/gitdir` back-pointer.
        let wt_bad_back = tmp.path().join("wt-bad-back");
        let wt2_git = main_repo.join(".git/worktrees/wt2");
        fs::create_dir_all(&wt_bad_back).unwrap();
        fs::create_dir_all(&wt2_git).unwrap();
        fs::write(
            wt_bad_back.join(".git"),
            format!("gitdir: {}\n", wt2_git.display()),
        )
        .unwrap();
        fs::write(wt2_git.join("commondir"), "../..\n").unwrap();
        assert!(
            resolve_git_excludes(&wt_bad_back).is_empty(),
            "missing back-pointer must be rejected"
        );
        fs::write(
            wt2_git.join("gitdir"),
            format!("{}\n", wt1_root.join(".git").display()),
        )
        .unwrap();
        assert!(
            resolve_git_excludes(&wt_bad_back).is_empty(),
            "mismatched back-pointer must be rejected"
        );

        // 4. Symlink/junction traversal on `gitdir`, `commondir`, `info/exclude`.
        let wt_junc = tmp.path().join("wt-junc");
        fs::create_dir_all(&wt_junc).unwrap();
        let junc_worktrees = tmp.path().join("junc-worktrees");
        make_dir_link(&main_repo.join(".git").join("worktrees"), &junc_worktrees);
        fs::write(
            wt_junc.join(".git"),
            format!("gitdir: {}\n", junc_worktrees.join("wt1").display()),
        )
        .unwrap();
        assert!(
            resolve_git_excludes(&wt_junc).is_empty(),
            "gitdir traversing a symlink/junction must be rejected"
        );

        // Regular repo with symlinked/junctioned `.git/info` rejects `info/exclude`.
        let reg_junc = tmp.path().join("reg-junc");
        fs::create_dir_all(reg_junc.join(".git")).unwrap();
        let real_info = tmp.path().join("real-info");
        fs::create_dir_all(&real_info).unwrap();
        fs::write(real_info.join("exclude"), "secret.log\n").unwrap();
        make_dir_link(&real_info, &reg_junc.join(".git").join("info"));
        assert!(
            resolve_git_excludes(&reg_junc).is_empty(),
            "symlinked/junctioned info/exclude must be rejected"
        );
    }

    #[test]
    fn user_named_opens_regular_transcripts_without_links_or_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.log");
        let real_dir = tmp.path().join("real-dir");
        fs::create_dir_all(&real_dir).unwrap();
        let named_tx = real_dir.join("named.jsonl");
        let unnamed_tx = real_dir.join("unnamed.jsonl");
        fs::write(
            &named_tx,
            json!({"type": "user", "message": {"role": "user", "content": "check target.log"}})
                .to_string(),
        )
        .unwrap();
        fs::write(
            &unnamed_tx,
            json!({"type": "user", "message": {"role": "user", "content": "unrelated"}})
                .to_string(),
        )
        .unwrap();
        let ev = |p: &Path| json!({"transcript_path": p});

        // 1. Regular files work.
        assert_eq!(user_named(&ev(&named_tx), &target), Some(true));
        assert_eq!(user_named(&ev(&unnamed_tx), &target), Some(false));

        // 2. Junction (Windows) / symlink (Unix) parent directory returns None.
        let link_dir = tmp.path().join("link-dir");
        make_dir_link(&real_dir, &link_dir);
        assert_eq!(
            user_named(&ev(&link_dir.join("named.jsonl")), &target),
            None,
            "transcript reached through a symlink/junction directory must return None"
        );

        // File symlink returns None when the OS permits creating one.
        let sym_tx = tmp.path().join("sym.jsonl");
        #[cfg(unix)]
        let file_linked = std::os::unix::fs::symlink(&named_tx, &sym_tx).is_ok();
        #[cfg(windows)]
        let file_linked = std::os::windows::fs::symlink_file(&named_tx, &sym_tx).is_ok();
        if file_linked {
            assert_eq!(
                user_named(&ev(&sym_tx), &target),
                None,
                "symlinked transcript file must return None"
            );
        }

        // 3. Oversized regular file returns None (checked on opened handle).
        let huge_tx = tmp.path().join("huge.jsonl");
        File::create(&huge_tx)
            .unwrap()
            .set_len(TRANSCRIPT_MAX + 1)
            .unwrap();
        assert_eq!(
            user_named(&ev(&huge_tx), &target),
            None,
            "oversized regular transcript must return None"
        );

        // 4. On Unix, a FIFO and /dev/zero must return None immediately without blocking.
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::time::{Duration, Instant};

            let fifo = tmp.path().join("transcript.fifo");
            let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
            // SAFETY: `c_fifo` is a valid NUL-terminated path in our temp directory.
            let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

            let start = Instant::now();
            assert_eq!(user_named(&ev(&fifo), &target), None);
            assert!(start.elapsed() < Duration::from_secs(2), "FIFO blocked");

            let start = Instant::now();
            assert_eq!(user_named(&ev(Path::new("/dev/zero")), &target), None);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "/dev/zero blocked or was read"
            );
        }
    }

    #[test]
    fn read_small_git_pointer_and_inspect_file_reject_links_and_bounds() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let pointer = real_dir.join("ptr");
        fs::write(&pointer, "gitdir: ../repo\n").unwrap();
        let huge_ptr = real_dir.join("huge");
        fs::write(&huge_ptr, vec![b'a'; 4097]).unwrap();

        assert_eq!(
            read_small_git_pointer(&pointer).as_deref(),
            Some("gitdir: ../repo\n")
        );
        assert_eq!(read_small_git_pointer(&huge_ptr), None);
        assert_eq!(read_small_git_pointer(&real_dir), None);

        let link_dir = tmp.path().join("linked");
        make_dir_link(&real_dir, &link_dir);
        assert_eq!(read_small_git_pointer(&link_dir.join("ptr")), None);

        let log = real_dir.join("sample.log");
        let content = numbered_lines(10);
        fs::write(&log, &content).unwrap();
        let size = content.len() as u64;
        let check = inspect_file(&log, size).unwrap();
        assert_eq!(check.lines, Some(10));
        assert!(!check.has_secret);
        // Size mismatch or link traversal fails open (`None`).
        assert!(inspect_file(&log, size + 1).is_none());
        assert!(inspect_file(&link_dir.join("sample.log"), size).is_none());
    }
}
