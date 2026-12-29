//! `footnote grep` (#382): native ripgrep-engine search (`ignore` + `grep-searcher` + `grep-regex`).
//!
//! Features designed specifically for AI coding agents:
//! - Ignore-aware parallel traversal with binary skipping and symlink/reparse-point rejection.
//! - Matches grouped by file (eliminating repeated file paths).
//! - Automatic enclosing-symbol annotation (`[fn foo L40-L82]`) when a Footnote Code graph exists.
//! - Hard inline output byte budget with reversible spillover to `footnote output <id>` (fail-closed on secrets).

use anyhow::{Context, Result, bail};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, sinks::Lossy};
use ignore::{
    WalkBuilder, WalkState,
    gitignore::{Gitignore, GitignoreBuilder},
    overrides::OverrideBuilder,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

const MAX_INLINE_BYTES: usize = 10_000;
const MAX_LINE_CHARS: usize = 200;
const MAX_IGNORE_BYTES: u64 = 1024 * 1024;

fn has_git_segment(path: &Path) -> bool {
    path.components()
        .any(|c| footnote_core::is_git_segment(&c.as_os_str().to_string_lossy()))
}

/// `.footnoteignore` rules that apply under one directory, nearest first.
type IgnoreChain = Arc<[Arc<Gitignore>]>;
type CachedChain = Result<IgnoreChain, Arc<str>>;

#[derive(Default)]
pub(crate) struct FootnoteIgnore {
    /// Per directory: its rules and those of every directory above it, up to the filesystem root.
    chains: HashMap<PathBuf, CachedChain>,
}

impl FootnoteIgnore {
    pub(crate) fn with_root(_root: PathBuf) -> Self {
        Self::default()
    }

    // Apply these exclusions separately so an explicit path or --glob cannot override them.
    #[cfg(any(test, feature = "code"))]
    pub(crate) fn ignores(&mut self, path: &Path, is_dir: bool) -> bool {
        self.try_ignores(path, is_dir).unwrap_or(true)
    }

    pub(crate) fn try_ignores(&mut self, path: &Path, is_dir: bool) -> Result<bool> {
        let Some(parent) = path.parent() else {
            return Ok(false);
        };
        let chain = self.chain(parent).map_err(|msg| anyhow::anyhow!("{msg}"))?;
        Ok(chain
            .iter()
            .any(|rules| rules.matched_path_or_any_parents(path, is_dir).is_ignore()))
    }

    fn check_dir(&mut self, dir: &Path) -> Result<()> {
        self.chain(dir)
            .map(|_| ())
            .map_err(|msg| anyhow::anyhow!("{msg}"))
    }

    fn chain(&mut self, dir: &Path) -> CachedChain {
        if let Some(chain) = self.chains.get(dir) {
            return chain.clone();
        }
        let mut missing = Vec::new();
        let mut state: CachedChain = Ok(Arc::from(Vec::new()));
        for ancestor in dir.ancestors() {
            if let Some(known) = self.chains.get(ancestor) {
                state = known.clone();
                break;
            }
            missing.push(ancestor);
        }
        for dir in missing.into_iter().rev() {
            if let Ok(chain) = &state {
                match load_footnote_ignore(dir) {
                    Ok(Some(own)) => {
                        state = Ok(std::iter::once(Arc::new(own))
                            .chain(chain.iter().cloned())
                            .collect());
                    }
                    Ok(None) => {}
                    Err(err) => {
                        state = Err(Arc::from(format!("{err:#}")));
                    }
                }
            }
            self.chains.insert(dir.to_path_buf(), state.clone());
        }
        state
    }
}

/// The rules of `dir/.footnoteignore`; missing returns `Ok(None)`, while links,
/// non-regular files, unreadable files, oversized files, and parse failures return `Err`.
fn load_footnote_ignore(dir: &Path) -> Result<Option<Gitignore>> {
    let ignore_file = dir.join(".footnoteignore");
    match footnote_core::no_links_leaf_meta(&ignore_file)? {
        Ok(meta) => {
            if !meta.is_file() {
                bail!("{} is not a regular file", ignore_file.display());
            }
            if meta.len() > MAX_IGNORE_BYTES {
                bail!(
                    "{} exceeds maximum size of {MAX_IGNORE_BYTES} bytes",
                    ignore_file.display()
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!("inspect {}", ignore_file.display())));
        }
    }
    let file = match footnote_core::state::open_regular_read(&ignore_file) {
        Ok(file) => file,
        Err(err) => {
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(None);
            }
            return Err(err);
        }
    };
    if file
        .metadata()
        .with_context(|| format!("inspect {}", ignore_file.display()))?
        .len()
        > MAX_IGNORE_BYTES
    {
        bail!(
            "{} exceeds maximum size of {MAX_IGNORE_BYTES} bytes",
            ignore_file.display()
        );
    }
    let mut raw = Vec::new();
    file.take(MAX_IGNORE_BYTES + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("read {}", ignore_file.display()))?;
    if raw.len() as u64 > MAX_IGNORE_BYTES {
        bail!(
            "{} exceeds maximum size of {MAX_IGNORE_BYTES} bytes",
            ignore_file.display()
        );
    }
    let mut builder = GitignoreBuilder::new(dir);
    let _ = builder.case_insensitive(cfg!(any(windows, target_os = "macos")));
    let source = Some(ignore_file.clone());
    for (i, raw_line) in raw.split(|&b| b == b'\n').enumerate() {
        let line_no = i + 1;
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let line = std::str::from_utf8(raw_line)
            .with_context(|| format!("invalid UTF-8 in {}:{line_no}", ignore_file.display()))?;
        let line = if i == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        builder
            .add_line(source.clone(), line)
            .with_context(|| format!("invalid rule in {}:{line_no}", ignore_file.display()))?;
    }
    builder
        .build()
        .map(Some)
        .with_context(|| format!("parse {}", ignore_file.display()))
}

pub struct Options<'a> {
    pub pattern: &'a str,
    pub path: &'a Path,
    pub glob: Option<&'a str>,
    pub ignore_case: bool,
    pub fixed_strings: bool,
    pub limit: usize,
    pub json: bool,
}

#[derive(Debug, Clone)]
struct MatchHit {
    file: String,
    line: u64,
    text: String,
    symbol: Option<String>,
}

fn trim_line(s: &str) -> String {
    let trimmed = s.trim_end_matches(['\r', '\n']).trim();
    if trimmed.chars().count() <= MAX_LINE_CHARS {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(MAX_LINE_CHARS).collect();
        out.push('…');
        out
    }
}

#[cfg(feature = "code")]
fn format_symbol(spans: &[footnote_code::SymbolSpan], line: u64) -> Option<String> {
    let ln = line as i64;
    let best = spans
        .iter()
        .filter(|s| s.line <= ln && ln <= s.end_line)
        .min_by_key(|s| (s.end_line - s.line, s.line))?;
    let short_kind = match best.kind.as_str() {
        "function" | "method" => "fn",
        "struct" => "struct",
        "enum" => "enum",
        "trait" => "trait",
        "class" => "class",
        "interface" => "iface",
        other => other,
    };
    Some(format!(
        "{short_kind} {} L{}-L{}",
        best.name, best.line, best.end_line
    ))
}

fn format_grouped(hits: &[MatchHit], include_all: bool, limit: usize) -> (String, usize, bool) {
    let cap = if include_all {
        hits.len()
    } else {
        limit.min(hits.len())
    };
    let mut out = String::new();
    let mut shown = 0usize;
    let mut truncated = cap < hits.len();
    for group in hits[..cap].chunk_by(|a, b| a.file == b.file) {
        let file = &group[0].file;
        let prev = out.len();
        out.push_str(file);
        out.push_str(" (");
        out.push_str(&group.len().to_string());
        out.push_str(")\n");
        if !include_all && out.len() > MAX_INLINE_BYTES && shown > 0 {
            out.truncate(prev);
            truncated = true;
            break;
        }
        for h in group {
            let line_start = out.len();
            out.push_str("  L");
            out.push_str(&h.line.to_string());
            if let Some(sym) = &h.symbol {
                out.push_str(" [");
                out.push_str(sym);
                out.push(']');
            }
            out.push(' ');
            out.push_str(&h.text);
            out.push('\n');
            if !include_all && out.len() > MAX_INLINE_BYTES && shown > 0 {
                out.truncate(line_start);
                return (out, shown, true);
            }
            shown += 1;
        }
    }
    (out, shown, truncated)
}

fn format_error_note(errors: usize) -> String {
    if errors == 1 {
        "1 file could not be read".to_string()
    } else {
        format!("{errors} files could not be read")
    }
}

#[cfg(feature = "code")]
fn resolve_code_db_ancestors(start_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    for anc in start_dir.ancestors() {
        if let Ok(db) = crate::app::resolve_code_db(anc)
            && db.is_file()
        {
            return Some((anc.to_path_buf(), db));
        }
    }
    None
}

#[cfg(feature = "code")]
fn db_rel_path(db_root: &Path, abs_search: &Path, is_file: bool, hit_file: &str) -> String {
    if is_file {
        abs_search
            .strip_prefix(db_root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| hit_file.to_string())
    } else {
        match abs_search.strip_prefix(db_root) {
            Ok(prefix) if !prefix.as_os_str().is_empty() => {
                let p = prefix.to_string_lossy().replace('\\', "/");
                format!("{p}/{hit_file}")
            }
            _ => hit_file.to_string(),
        }
    }
}

pub fn run(opts: &Options<'_>) -> Result<Value> {
    if opts.pattern.is_empty() {
        bail!("pattern must not be empty");
    }
    if !opts.path.exists() {
        bail!("path not found: {}", opts.path.display());
    }
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(opts.ignore_case)
        .fixed_strings(opts.fixed_strings)
        .build(opts.pattern)
        .with_context(|| format!("invalid search pattern: {:?}", opts.pattern))?;

    let mut hits: Vec<MatchHit> = Vec::new();
    let absolute = std::path::absolute(opts.path)?;
    footnote_core::no_links(&absolute)
        .map_err(|e| anyhow::anyhow!("refusing to search {}: {e}", opts.path.display()))?;
    if has_git_segment(&absolute) {
        bail!("refusing to search git metadata: {}", opts.path.display());
    }
    let is_file = opts.path.is_file();
    let mut errors = 0usize;
    if is_file {
        if !FootnoteIgnore::default()
            .try_ignores(&absolute, false)
            .map_err(|e| anyhow::anyhow!("refusing to search {}: {e}", opts.path.display()))?
        {
            let rel = opts
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| opts.path.to_string_lossy().replace('\\', "/"));
            let mut searcher = SearcherBuilder::new()
                .binary_detection(BinaryDetection::quit(b'\x00'))
                .line_number(true)
                .build();
            if let Ok(file) = footnote_core::state::open_regular_read(&absolute) {
                if searcher
                    .search_file(
                        &matcher,
                        &file,
                        Lossy(|line_num, line| {
                            hits.push(MatchHit {
                                file: rel.clone(),
                                line: line_num,
                                text: trim_line(line),
                                symbol: None,
                            });
                            Ok(true)
                        }),
                    )
                    .is_err()
                {
                    errors += 1;
                }
            } else {
                errors += 1;
            }
        }
    } else {
        FootnoteIgnore::with_root(absolute.to_path_buf())
            .check_dir(&absolute)
            .map_err(|e| anyhow::anyhow!("refusing to search {}: {e}", opts.path.display()))?;

        let mut builder = WalkBuilder::new(&absolute);
        builder
            .follow_links(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .require_git(false)
            .hidden(true);

        if let Some(glob) = opts.glob {
            let mut ov = OverrideBuilder::new(&absolute);
            ov.add(glob)
                .with_context(|| format!("invalid --glob pattern: {glob:?}"))?;
            builder.overrides(ov.build()?);
        }

        struct Batch<'a> {
            out: &'a Mutex<Vec<MatchHit>>,
            local: Vec<MatchHit>,
        }
        impl Drop for Batch<'_> {
            fn drop(&mut self) {
                if !self.local.is_empty()
                    && let Ok(mut guard) = self.out.lock()
                {
                    guard.append(&mut self.local);
                }
            }
        }

        let collected: Mutex<Vec<MatchHit>> = Mutex::new(Vec::new());
        let ignore_error: Mutex<Option<String>> = Mutex::new(None);
        let ignore_error_ref = &ignore_error;
        let walk_errors = AtomicUsize::new(0);
        let walk_errors_ref = &walk_errors;
        let matcher = &matcher;
        let absolute = &absolute;
        builder.build_parallel().run(|| {
            let mut batch = Batch {
                out: &collected,
                local: Vec::new(),
            };
            let mut searcher = SearcherBuilder::new()
                .binary_detection(BinaryDetection::quit(b'\x00'))
                .line_number(true)
                .build();
            let mut ignored = FootnoteIgnore::with_root(absolute.to_path_buf());
            Box::new(move |entry| {
                match entry {
                    Ok(e) => {
                        if footnote_core::is_link(e.path()) || has_git_segment(e.path()) {
                            return WalkState::Skip;
                        }
                        if let Some(ft) = e.file_type() {
                            match ignored.try_ignores(e.path(), ft.is_dir()) {
                                Ok(true) => return WalkState::Skip,
                                Ok(false) => {}
                                Err(err) => {
                                    if let Ok(mut guard) = ignore_error_ref.lock()
                                        && guard.is_none()
                                    {
                                        *guard = Some(format!("{err:#}"));
                                    }
                                    return WalkState::Quit;
                                }
                            }
                            if ft.is_dir()
                                && let Err(err) = ignored.check_dir(e.path())
                            {
                                if let Ok(mut guard) = ignore_error_ref.lock()
                                    && guard.is_none()
                                {
                                    *guard = Some(format!("{err:#}"));
                                }
                                return WalkState::Quit;
                            }
                        }
                        if e.file_type().is_some_and(|ft| ft.is_file()) {
                            let mut rel: Option<String> = None;
                            if let Ok(file) = footnote_core::state::open_regular_read(e.path()) {
                                if searcher
                                    .search_file(
                                        matcher,
                                        &file,
                                        Lossy(|line_num, line| {
                                            let file = rel
                                                .get_or_insert_with(|| {
                                                    e.path()
                                                        .strip_prefix(absolute)
                                                        .unwrap_or(e.path())
                                                        .to_string_lossy()
                                                        .replace('\\', "/")
                                                })
                                                .clone();
                                            batch.local.push(MatchHit {
                                                file,
                                                line: line_num,
                                                text: trim_line(line),
                                                symbol: None,
                                            });
                                            Ok(true)
                                        }),
                                    )
                                    .is_err()
                                {
                                    walk_errors_ref.fetch_add(1, Ordering::Relaxed);
                                }
                            } else {
                                walk_errors_ref.fetch_add(1, Ordering::Relaxed);
                            }
                            if batch.local.len() >= 128
                                && let Ok(mut guard) = batch.out.lock()
                            {
                                guard.append(&mut batch.local);
                            }
                        }
                    }
                    Err(_) => {
                        walk_errors_ref.fetch_add(1, Ordering::Relaxed);
                    }
                }
                WalkState::Continue
            })
        });
        if let Some(err) = ignore_error.into_inner().unwrap_or_default() {
            bail!("refusing to search {}: {err}", opts.path.display());
        }
        hits = collected.into_inner().unwrap_or_default();
        errors = walk_errors.into_inner();
    }

    hits.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.line.cmp(&b.line)));
    let total_files = hits.chunk_by(|a, b| a.file == b.file).count();

    // Annotate matches with enclosing symbol + line range when a Footnote Code graph exists (#382).
    #[cfg(feature = "code")]
    let annotated = {
        let mut count = 0usize;
        let search_dir = if is_file {
            absolute.parent().unwrap_or(absolute.as_path())
        } else {
            absolute.as_path()
        };
        if !hits.is_empty()
            && let Some((db_root, db)) = resolve_code_db_ancestors(search_dir)
        {
            let matched_files: Vec<String> = hits
                .chunk_by(|a, b| a.file == b.file)
                .map(|group| db_rel_path(&db_root, &absolute, is_file, &group[0].file))
                .collect();
            let spans = footnote_code::enclosing_symbols(&db, &matched_files);
            for (group, key) in hits
                .chunk_by_mut(|a, b| a.file == b.file)
                .zip(matched_files)
            {
                if let Some(file_spans) = spans.get(&key) {
                    for h in group {
                        if let Some(sym) = format_symbol(file_spans, h.line) {
                            h.symbol = Some(sym);
                            count += 1;
                        }
                    }
                }
            }
        }
        count
    };
    #[cfg(not(feature = "code"))]
    let annotated = 0usize;

    let limit = opts.limit.max(1);
    let (mut inline_text, shown, truncated) = format_grouped(&hits, false, limit);
    let mut handle: Option<String> = None;
    let mut secret_redacted = false;

    if truncated {
        if hits.iter().any(|h| crate::run::contains_secrets(&h.text)) {
            secret_redacted = true;
            inline_text.push_str(&format!(
                "... truncated ({shown}/{} matches across {total_files} files; handle omitted: secret-like token detected)\n",
                hits.len()
            ));
        } else {
            let (full_text, _, _) = format_grouped(&hits, true, hits.len());
            if crate::run::contains_secrets(&full_text) {
                secret_redacted = true;
                inline_text.push_str(&format!(
                    "... truncated ({shown}/{} matches across {total_files} files; handle omitted: secret-like token detected)\n",
                    hits.len()
                ));
            } else if let Ok(id) = crate::run::store_raw_output(&full_text) {
                inline_text.push_str(&format!(
                    "... truncated ({shown}/{} matches across {total_files} files; full output saved to `{id}` — run `footnote output {id} --grep <pat>`)\n",
                    hits.len()
                ));
                handle = Some(id);
            } else {
                inline_text.push_str(&format!(
                    "... truncated ({shown}/{} matches across {total_files} files)\n",
                    hits.len()
                ));
            }
        }
    }

    if opts.json {
        let items: Vec<Value> = hits
            .iter()
            .take(shown)
            .map(|h| {
                json!({
                    "file": h.file,
                    "line": h.line,
                    "symbol": h.symbol,
                    "text": h.text,
                })
            })
            .collect();
        return Ok(json!({
            "pattern": opts.pattern,
            "total_matches": hits.len(),
            "total_files": total_files,
            "shown": shown,
            "annotated_symbols": annotated,
            "errors": errors,
            "truncated": truncated,
            "handle": handle,
            "secret_redacted": secret_redacted,
            "matches": items,
        }));
    }

    if hits.is_empty() {
        if errors > 0 {
            println!(
                "no matches for {:?} ({})",
                opts.pattern,
                format_error_note(errors)
            );
        } else {
            println!("no matches for {:?}", opts.pattern);
        }
    } else {
        print!("{inline_text}");
        if errors > 0 {
            println!("warning: {}", format_error_note(errors));
        }
    }
    Ok(Value::Null)
}

#[cfg(all(test, feature = "code"))]
mod tests {
    use super::*;

    #[test]
    fn single_file_and_subdir_grep_walk_ancestors_for_code_db() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let sub = repo.join("src").join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("alpha.rs");
        std::fs::write(
            &file,
            "pub fn greet_target() -> &'static str {\n    \"needle_token\"\n}\n",
        )
        .unwrap();

        let db = crate::app::code_db(&repo).unwrap();
        if let Some(parent) = db.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        footnote_code::index_fast(&repo, &db).unwrap();

        // Single-file grep must walk ancestors to find repo's code.db and map the path to `src/nested/alpha.rs`.
        let file_out = run(&Options {
            pattern: "needle_token",
            path: &file,
            glob: None,
            ignore_case: false,
            fixed_strings: true,
            limit: 50,
            json: true,
        })
        .unwrap();
        assert_eq!(file_out["annotated_symbols"], json!(1), "{file_out}");
        let sym = file_out["matches"][0]["symbol"].as_str().unwrap_or("");
        assert!(sym.contains("greet_target"), "expected greet_target: {sym}");

        // Subdirectory grep must also walk ancestors to find repo's code.db and annotate matches.
        let sub_out = run(&Options {
            pattern: "needle_token",
            path: &sub,
            glob: None,
            ignore_case: false,
            fixed_strings: true,
            limit: 50,
            json: true,
        })
        .unwrap();
        assert_eq!(sub_out["annotated_symbols"], json!(1), "{sub_out}");
        let sub_sym = sub_out["matches"][0]["symbol"].as_str().unwrap_or("");
        assert!(
            sub_sym.contains("greet_target"),
            "expected greet_target: {sub_sym}"
        );

        let _ = std::fs::remove_file(&db);
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn cached_ignore_chains_keep_every_ancestor_rule() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let deep = root.join("a").join("b");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(dir.path().join(".footnoteignore"), "above.rs\n").unwrap();
        std::fs::write(root.join("a").join(".footnoteignore"), "mid.rs\n").unwrap();
        let mut ignore = FootnoteIgnore::with_root(root.clone());
        // Twice: the second round answers from the cached chains.
        for _ in 0..2 {
            assert!(ignore.ignores(&root.join("above.rs"), false));
            assert!(ignore.ignores(&deep.join("above.rs"), false));
            assert!(ignore.ignores(&deep.join("mid.rs"), false));
            assert!(!ignore.ignores(&root.join("mid.rs"), false));
            assert!(!ignore.ignores(&deep.join("kept.rs"), false));
        }
    }

    #[test]
    fn grep_blocks_git_explicit_targets_and_symlink_ignore() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let git_dir = repo.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let git_cfg = git_dir.join("config");
        std::fs::write(&git_cfg, "[core]\n\tsecret_token = abc123\n").unwrap();

        let file_res = run(&Options {
            pattern: "secret_token",
            path: &git_cfg,
            glob: None,
            ignore_case: false,
            fixed_strings: true,
            limit: 10,
            json: true,
        });
        assert!(
            file_res.is_err(),
            "explicit .git/config target must be refused"
        );

        let dir_res = run(&Options {
            pattern: "secret_token",
            path: &git_dir,
            glob: None,
            ignore_case: false,
            fixed_strings: true,
            limit: 10,
            json: true,
        });
        assert!(
            dir_res.is_err(),
            "explicit .git directory target must be refused"
        );

        let outside = dir.path().join("outside_ignore");
        std::fs::write(&outside, "*.rs\n").unwrap();
        let link_repo = dir.path().join("link_repo");
        std::fs::create_dir_all(&link_repo).unwrap();
        let ignore_link = link_repo.join(".footnoteignore");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &ignore_link).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &ignore_link).is_ok();
        if linked {
            let target = link_repo.join("main.rs");
            std::fs::write(&target, "fn main() {}\n").unwrap();
            assert!(
                FootnoteIgnore::default()
                    .try_ignores(&target, false)
                    .is_err(),
                "symlinked .footnoteignore must fail closed"
            );
            assert!(
                FootnoteIgnore::default().ignores(&target, false),
                "symlinked .footnoteignore must fail closed"
            );
        }
    }

    #[test]
    fn oversized_footnoteignore_fails_closed_without_leaking() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let secret = repo.join("secret.txt");
        let public = repo.join("public.txt");
        std::fs::write(&secret, "top_secret_marker\n").unwrap();
        std::fs::write(&public, "top_secret_marker\n").unwrap();

        let mut ignore_contents = String::from("secret.txt\n");
        let comment = "# padding comment line for oversized ignore file\n";
        while ignore_contents.len() as u64 <= MAX_IGNORE_BYTES {
            ignore_contents.push_str(comment);
        }
        std::fs::write(repo.join(".footnoteignore"), &ignore_contents).unwrap();

        for (target, glob) in [
            (repo.as_path(), None),
            (repo.as_path(), Some("*.txt")),
            (secret.as_path(), None),
        ] {
            let res = run(&Options {
                pattern: "top_secret_marker",
                path: target,
                glob,
                ignore_case: false,
                fixed_strings: true,
                limit: 10,
                json: true,
            });
            let err = res.expect_err("oversized .footnoteignore must fail closed");
            let msg = format!("{err:#}");
            assert!(
                !msg.contains("top_secret_marker"),
                "error leaked matched content: {msg}"
            );
        }
        assert!(
            FootnoteIgnore::default().ignores(&secret, false),
            "oversized .footnoteignore must fail closed for bool callers"
        );
    }

    #[test]
    fn invalid_utf8_and_glob_in_footnoteignore_fail_closed() {
        let dir = tempfile::tempdir().unwrap();

        let utf8_repo = dir.path().join("utf8_repo");
        std::fs::create_dir_all(&utf8_repo).unwrap();
        let utf8_ignore = utf8_repo.join(".footnoteignore");
        std::fs::write(&utf8_ignore, b"secret.txt\n\xff\xfe\n").unwrap();
        let utf8_target = utf8_repo.join("secret.txt");
        std::fs::write(&utf8_target, "top_secret_marker\n").unwrap();

        let err = FootnoteIgnore::default()
            .try_ignores(&utf8_target, false)
            .expect_err("invalid UTF-8 .footnoteignore must fail closed");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(".footnoteignore") && msg.contains(":2"),
            "expected file path and line number in error: {msg}"
        );
        assert!(
            FootnoteIgnore::default().ignores(&utf8_target, false),
            "invalid UTF-8 .footnoteignore must fail closed for bool callers"
        );

        let glob_repo = dir.path().join("glob_repo");
        std::fs::create_dir_all(&glob_repo).unwrap();
        let glob_ignore = glob_repo.join(".footnoteignore");
        std::fs::write(&glob_ignore, "ok.txt\n[z-a]\n").unwrap();
        let glob_target = glob_repo.join("ok.txt");
        std::fs::write(&glob_target, "top_secret_marker\n").unwrap();

        let err = FootnoteIgnore::default()
            .try_ignores(&glob_target, false)
            .expect_err("invalid glob in .footnoteignore must fail closed");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(".footnoteignore"),
            "expected file path in error: {msg}"
        );
        assert!(
            FootnoteIgnore::default().ignores(&glob_target, false),
            "invalid glob in .footnoteignore must fail closed for bool callers"
        );
    }
}
