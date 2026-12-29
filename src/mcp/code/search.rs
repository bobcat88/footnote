//! `footnote_code(op="search")`: regex, `glob:` and `git:` patterns over one project.

use super::batch::{compute_water_fill_budgets, json_inner_len, truncate_utf8_for_json};
use super::git::run_git_readonly_bounded;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(super) fn glob_to_regex(pat: &str) -> Result<regex::Regex> {
    let mut re = String::from("^");
    let chars: Vec<char> = pat.trim().chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        re.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        re.push_str(".*");
                        i += 2;
                    }
                } else {
                    re.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                re.push_str("[^/]");
                i += 1;
            }
            '{' => {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '}') {
                    let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                    let alts: Vec<String> = inner.split(',').map(regex::escape).collect();
                    re.push_str("(?:");
                    re.push_str(&alts.join("|"));
                    re.push(')');
                    i += rel_end + 2;
                } else {
                    re.push_str("\\{");
                    i += 1;
                }
            }
            c => {
                re.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }
    re.push('$');
    regex::RegexBuilder::new(&re)
        .size_limit(256 * 1024)
        .dfa_size_limit(256 * 1024)
        .build()
        .with_context(|| format!("invalid glob pattern: {pat}"))
}

pub(super) fn is_git_component(seg: &std::ffi::OsStr) -> bool {
    footnote_code::read::is_git_segment(&seg.to_string_lossy())
}

/// Link or reparse point, told from what the walker already holds: on Windows the directory listing carries the
/// attributes; elsewhere the entry's type says "symlink".
fn walked_link(entry: &ignore::DirEntry) -> bool {
    #[cfg(windows)]
    {
        entry
            .metadata()
            .is_ok_and(|m| footnote_core::is_link_meta(&m))
    }
    #[cfg(not(windows))]
    {
        entry.path_is_symlink()
    }
}

pub(super) fn code_search(
    root: &Path,
    patterns: &[String],
    limit_per_pattern: usize,
) -> Result<Value> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    code_search_with(root, patterns, limit_per_pattern, threads, 64).map(|(v, _)| v)
}

/// Files whose contents were read, so tests can count work instead of timing it.
pub(super) type FilesRead = usize;

pub(super) const MAX_SEARCH_FILE_BYTES: u64 = 1_048_576;

pub(super) const MAX_SEARCH_FILES: usize = 50_000;

pub(super) const MAX_SEARCH_DURATION: std::time::Duration = std::time::Duration::from_secs(10);

/// [`scan_file_hits_into`] with a buffer of its own.
#[cfg(test)]
pub(super) fn scan_file_hits(
    path: &Path,
    res: &[Option<&regex::Regex>],
    max: usize,
    read: &std::sync::atomic::AtomicUsize,
) -> Vec<Vec<(usize, String)>> {
    scan_file_hits_into(path, res, max, read, &mut Vec::new())
}

/// One file's regex hits per pattern index, each capped at `max` (the most the merge can ever keep). `bytes` is scratch
/// space reused across files. The one link, type and size check of a read file happens here, next to the open.
pub(super) fn scan_file_hits_into(
    path: &Path,
    res: &[Option<&regex::Regex>],
    max: usize,
    read: &std::sync::atomic::AtomicUsize,
    bytes: &mut Vec<u8>,
) -> Vec<Vec<(usize, String)>> {
    use std::io::Read as _;
    const SCAN_NONE: Vec<(usize, String)> = Vec::new();
    let mut hits = vec![SCAN_NONE; res.len()];
    let Ok(file) = footnote_core::state::open_regular_read(path) else {
        return hits;
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.len() <= MAX_SEARCH_FILE_BYTES)
    {
        return hits;
    }
    bytes.clear();
    if file
        .take(MAX_SEARCH_FILE_BYTES + 1)
        .read_to_end(bytes)
        .is_err()
        || bytes.len() as u64 > MAX_SEARCH_FILE_BYTES
    {
        return hits;
    }
    read.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return hits;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return hits;
    };
    for (idx, re) in res.iter().enumerate() {
        let Some(re) = re else { continue };
        for (line_no, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let trimmed = line.trim();
                let snippet = if trimmed.len() > 160 {
                    let end = trimmed.floor_char_boundary(160);
                    format!("{}...", &trimmed[..end])
                } else {
                    trimmed.to_string()
                };
                hits[idx].push((line_no + 1, snippet));
                if hits[idx].len() >= max {
                    break;
                }
            }
        }
    }
    hits
}

/// Walk order is fixed by one sequential walker. Files are read and matched in chunks of `chunk` on `threads`
/// threads, then merged in walk order, so the output equals a one-file-at-a-time search (`threads = 1`, `chunk = 1`).
pub(super) fn code_search_with(
    root: &Path,
    patterns: &[String],
    limit_per_pattern: usize,
    threads: usize,
    chunk: usize,
) -> Result<(Value, FilesRead)> {
    code_search_with_limits(
        root,
        patterns,
        limit_per_pattern,
        threads,
        chunk,
        MAX_SEARCH_FILES,
        std::time::Instant::now() + MAX_SEARCH_DURATION,
    )
}

pub(super) fn code_search_with_limits(
    root: &Path,
    patterns: &[String],
    limit_per_pattern: usize,
    threads: usize,
    chunk: usize,
    max_files: usize,
    deadline: std::time::Instant,
) -> Result<(Value, FilesRead)> {
    const SEARCH_MAX_BYTES: usize = 8_400;
    let files_read = std::sync::atomic::AtomicUsize::new(0);
    let canon_root = std::fs::canonicalize(root)
        .with_context(|| format!("cannot canonicalize {}", root.display()))?;
    let max_matches = limit_per_pattern.min(50);

    enum SearchKind<'a> {
        Regex(&'a str, regex::Regex),
        Glob(&'a str, regex::Regex),
        Git(&'a str, &'a str),
    }

    let mut kinds = Vec::with_capacity(patterns.len());
    let mut needs_walk = false;
    let mut needs_read = false;
    for pat in patterns {
        if let Some(g) = pat.strip_prefix("glob:") {
            needs_walk = true;
            kinds.push(SearchKind::Glob(pat.as_str(), glob_to_regex(g)?));
        } else if let Some(g) = pat.strip_prefix("git:") {
            kinds.push(SearchKind::Git(pat.as_str(), g));
        } else {
            needs_walk = true;
            needs_read = true;
            let re = regex::RegexBuilder::new(pat)
                .size_limit(256 * 1024)
                .dfa_size_limit(256 * 1024)
                .build()
                .with_context(|| format!("invalid search regex: {pat}"))?;
            kinds.push(SearchKind::Regex(pat.as_str(), re));
        }
    }

    let mut per_pat_matches: Vec<Vec<(String, usize, String)>> = vec![Vec::new(); kinds.len()];
    let walked_full =
        |kinds: &[SearchKind<'_>], found: &[Vec<(String, usize, String)>], max: usize| {
            kinds.iter().zip(found).all(|(k, f)| match k {
                SearchKind::Git(..) => true,
                _ => f.len() >= max,
            })
        };
    let mut per_pat_git: Vec<Option<String>> = vec![None; kinds.len()];

    let mut git_truncated = false;
    for (idx, kind) in kinds.iter().enumerate() {
        if let SearchKind::Git(_, args) = kind {
            let (out, truncated) = run_git_readonly_bounded(&canon_root, args)?;
            per_pat_git[idx] = Some(out);
            git_truncated |= truncated;
        }
    }

    let mut walk_truncated = false;
    let timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if needs_walk && std::time::Instant::now() >= deadline {
        timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
        walk_truncated = true;
    } else if needs_walk {
        let mut files_walked = 0usize;
        let walk_timed_out = std::sync::Arc::clone(&timed_out);
        let walk_ignore =
            std::sync::Mutex::new(crate::grep::FootnoteIgnore::with_root(canon_root.clone()));
        let filter_root = canon_root.clone();
        let walker = ignore::WalkBuilder::new(&canon_root)
            .follow_links(false)
            .hidden(false)
            .filter_entry(move |e| {
                // The clock is read per directory; the chunk and scan loops check it for files.
                let is_dir = e.file_type().is_some_and(|ft| ft.is_dir());
                if walk_timed_out.load(std::sync::atomic::Ordering::Relaxed)
                    || (is_dir && std::time::Instant::now() >= deadline)
                {
                    walk_timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
                    return false;
                }
                if e.depth() == 0 {
                    return true;
                }
                let p = e.path();
                if p.strip_prefix(&filter_root)
                    .unwrap_or(p)
                    .components()
                    .any(|c| is_git_component(c.as_os_str()))
                {
                    return false;
                }
                if walked_link(e) {
                    return false;
                }
                !walk_ignore
                    .lock()
                    .map(|mut ig| ig.ignores(p, is_dir))
                    .unwrap_or(true)
            })
            .build()
            .flatten();
        let regexes: Vec<Option<&regex::Regex>> = kinds
            .iter()
            .map(|k| match k {
                SearchKind::Regex(_, re) => Some(re),
                _ => None,
            })
            .collect();
        let chunk = chunk.max(1);
        let threads = threads.max(1);
        // One read buffer per thread, kept across chunks.
        let mut buffers: Vec<Vec<u8>> = vec![Vec::new(); threads];
        let mut files = walker.filter_map(|entry| {
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return None;
            }
            // The walk starts at the canonical root, skips links and applies the ignore rules to this same path in
            // `filter_entry`, so the entry's path is already canonical and checked: no second canonicalize or ignore pass.
            let path = entry.path();
            let rel = path
                .strip_prefix(&canon_root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            Some((rel, entry.into_path()))
        });
        'walk: loop {
            if timed_out.load(std::sync::atomic::Ordering::Relaxed)
                || std::time::Instant::now() >= deadline
            {
                timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
                walk_truncated = true;
                break;
            }
            let remaining = max_files.saturating_sub(files_walked);
            if remaining == 0 {
                if files.next().is_some() || timed_out.load(std::sync::atomic::Ordering::Relaxed) {
                    walk_truncated = true;
                }
                break;
            }
            let batch: Vec<_> = files.by_ref().take(chunk.min(remaining)).collect();
            if timed_out.load(std::sync::atomic::Ordering::Relaxed) {
                walk_truncated = true;
                break;
            }
            if batch.is_empty() {
                break;
            }
            files_walked = files_walked.saturating_add(batch.len());
            // Read and match in parallel; the hits are independent of other files and capped at `max_matches`.
            let scan = |(_, path): &(String, PathBuf), bytes: &mut Vec<u8>| {
                if timed_out.load(std::sync::atomic::Ordering::Relaxed)
                    || std::time::Instant::now() >= deadline
                {
                    timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
                    return None;
                }
                Some(if needs_read {
                    scan_file_hits_into(path, &regexes, max_matches, &files_read, bytes)
                } else {
                    Vec::new()
                })
            };
            type FileHits = Vec<Vec<(usize, String)>>;
            let hits: Vec<Option<FileHits>> = if threads == 1 || batch.len() == 1 {
                batch
                    .iter()
                    .map(|file| scan(file, &mut buffers[0]))
                    .collect()
            } else {
                let per = batch.len().div_ceil(threads);
                std::thread::scope(|scope| {
                    let handles: Vec<_> = batch
                        .chunks(per)
                        .zip(&mut buffers)
                        .map(|(part, bytes)| {
                            let scan = &scan;
                            scope.spawn(move || {
                                part.iter()
                                    .map(|file| scan(file, bytes))
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                        .collect()
                })
            };
            // Merge in walk order, with the same per-file steps and cut-off as a sequential search.
            for ((rel, _), maybe_hits) in batch.iter().zip(hits) {
                let Some(file_hits) = maybe_hits else {
                    walk_truncated = true;
                    break 'walk;
                };
                for (idx, kind) in kinds.iter().enumerate() {
                    if let SearchKind::Glob(_, re) = kind
                        && per_pat_matches[idx].len() < max_matches
                        && re.is_match(rel)
                    {
                        per_pat_matches[idx].push((rel.clone(), 0, String::new()));
                    }
                }
                // Every walked pattern is full: later files could only be discarded, so the result is already final.
                if walked_full(&kinds, &per_pat_matches, max_matches) {
                    break 'walk;
                }
                for (idx, hit) in file_hits.into_iter().enumerate() {
                    for (line_no, snippet) in hit {
                        if per_pat_matches[idx].len() >= max_matches {
                            break;
                        }
                        per_pat_matches[idx].push((rel.clone(), line_no, snippet));
                    }
                }
            }
            if timed_out.load(std::sync::atomic::Ordering::Relaxed) {
                walk_truncated = true;
                break;
            }
        }
    }

    let mut sections: Vec<String> = Vec::with_capacity(kinds.len());
    for (idx, kind) in kinds.iter().enumerate() {
        let pat = match kind {
            SearchKind::Regex(p, _) | SearchKind::Glob(p, _) | SearchKind::Git(p, _) => *p,
        };
        let mut sec = format!("=== {pat} ===\n");
        if let Some(git_out) = &per_pat_git[idx] {
            sec.push_str(git_out);
            if !sec.ends_with('\n') {
                sec.push('\n');
            }
        } else {
            let mut last_file = String::new();
            for (file, line_no, snippet) in &per_pat_matches[idx] {
                if *line_no == 0 {
                    sec.push_str(file);
                    sec.push('\n');
                } else {
                    if file != &last_file {
                        sec.push_str(file);
                        sec.push('\n');
                        last_file = file.clone();
                    }
                    sec.push_str(&format!("  {line_no} {snippet}\n"));
                }
            }
        }
        sections.push(sec);
    }

    let mut value = pack_search_sections(sections, SEARCH_MAX_BYTES);
    if walk_truncated || git_truncated {
        value["truncated"] = json!(true);
    }
    Ok((value, files_read.load(std::sync::atomic::Ordering::Relaxed)))
}

pub(super) fn pack_search_sections(sections: Vec<String>, max_bytes: usize) -> Value {
    const SEARCH_ENVELOPE_BYTES: usize = 44;
    const TRUNC_SUFFIX: &str = "\n... [truncated]\n";
    let suffix_json_len = json_inner_len(TRUNC_SUFFIX);
    let lens: Vec<usize> = sections.iter().map(|s| json_inner_len(s)).collect();
    let budgets =
        compute_water_fill_budgets(&lens, max_bytes.saturating_sub(SEARCH_ENVELOPE_BYTES));
    let mut out = String::new();
    let mut truncated = false;
    for (i, sec) in sections.into_iter().enumerate() {
        let budget = budgets[i];
        if lens[i] <= budget {
            out.push_str(&sec);
        } else {
            truncated = true;
            if budget >= suffix_json_len {
                let keep = truncate_utf8_for_json(&sec, budget - suffix_json_len);
                out.push_str(keep);
                out.push_str(TRUNC_SUFFIX);
            }
        }
    }
    json!({
        "op": "search",
        "text": out,
        "truncated": truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_search_allows_repo_under_dot_git_parent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join(".git").join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn needle_git_parent() {}\n").unwrap();
        std::fs::write(repo.join(".git/config"), "needle_git_parent\n").unwrap();

        let (res, _) = code_search_with_limits(
            &repo,
            &["needle_git_parent".to_string()],
            10,
            1,
            4,
            100,
            std::time::Instant::now() + MAX_SEARCH_DURATION,
        )
        .unwrap();
        let text = res["text"].as_str().unwrap();
        assert!(text.contains("src/lib.rs"), "expected src/lib.rs in {text}");
        assert!(
            !text.contains(".git/config"),
            "must skip repo .git/: {text}"
        );
    }
}
