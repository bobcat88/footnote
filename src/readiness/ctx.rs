//! Repository inventory, bounded file reads, manifest/JSON scanners, and citation helpers for `footnote readiness`.

use anyhow::{Result, bail};
use ignore::WalkBuilder;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use super::Finding;
use super::git::{GitFacts, load_git_facts};
use super::graph::query_code_graph;

const MAX_FILES: usize = 20_000;
const MAX_DEPTH: usize = 12;
pub(super) const MAX_FILE_BYTES: u64 = 256 * 1024;
pub(super) const MAX_READS: usize = 256;
pub(super) const MAX_SCRIPTS_SCANNED: usize = 32;
const PROBE_TEST_LIMIT: usize = 256;

const SKIP_DIRS_ANY_DEPTH: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "venv",
    ".venv",
    "__pycache__",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".gradle",
    "obj",
    "coverage",
    ".next",
];

const SKIP_DIRS_ROOT_ONLY: &[&str] = &["dist", "build", "out", "vendor", "bin"];

const CI_FIXED: &[&str] = &[
    ".gitlab-ci.yml",
    ".circleci/config.yml",
    "azure-pipelines.yml",
    "bitbucket-pipelines.yml",
    "Jenkinsfile",
];

pub(super) const HOOKS: &[&str] = &[
    ".pre-commit-config.yaml",
    "lefthook.yml",
    ".husky/pre-commit",
    ".husky/pre-push",
    ".githooks/pre-commit",
    ".githooks/pre-push",
];

const TASKS: &[&str] = &[
    "Makefile",
    "justfile",
    "Justfile",
    "Taskfile.yml",
    "Taskfile.yaml",
    "package.json",
    "tox.ini",
    "noxfile.py",
];

const MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "requirements.txt",
    "go.mod",
];

pub(super) struct Ctx {
    pub(super) target: PathBuf,
    pub(super) root: PathBuf,
    inventory: OnceCell<(Vec<(String, u64)>, bool)>,
    reads: Cell<usize>,
    pub(super) reads_truncated: Cell<bool>,
    cache: RefCell<BTreeMap<String, Option<Rc<str>>>>,
    ci_files: OnceCell<Vec<String>>,
    automation_files: OnceCell<Vec<String>>,
    git: OnceCell<GitFacts>,
    graph: OnceCell<(&'static str, Finding)>,
}

#[cfg(any(target_os = "macos", test))]
const MACOS_SYSTEM_ALIASES: &[(&str, &str)] = &[
    ("/var", "/private/var"),
    ("/tmp", "/private/tmp"),
    ("/etc", "/private/etc"),
];

#[cfg(any(target_os = "macos", test))]
fn is_expected_alias_target(link_target: &Path, expected_canonical: &Path) -> bool {
    link_target == expected_canonical
        || expected_canonical
            .strip_prefix("/")
            .is_ok_and(|rel| link_target == rel)
}

#[cfg(any(target_os = "macos", test))]
fn resolve_macos_system_alias(
    abs: &Path,
    is_verified_alias: impl Fn(&Path, &Path) -> bool,
) -> Option<PathBuf> {
    for &(alias, canonical) in MACOS_SYSTEM_ALIASES {
        let alias_path = Path::new(alias);
        let canonical_path = Path::new(canonical);
        if let Ok(rest) = abs.strip_prefix(alias_path)
            && is_verified_alias(alias_path, canonical_path)
        {
            return Some(if rest.as_os_str().is_empty() {
                canonical_path.to_path_buf()
            } else {
                canonical_path.join(rest)
            });
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn is_verified_macos_alias(alias: &Path, expected_canonical: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(alias) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    let Ok(link_target) = std::fs::read_link(alias) else {
        return false;
    };
    is_expected_alias_target(&link_target, expected_canonical)
}

fn check_target_no_links(abs: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    if let Some(resolved) = resolve_macos_system_alias(abs, is_verified_macos_alias) {
        return footnote_core::no_links(&resolved);
    }
    footnote_core::no_links(abs)
}

impl Ctx {
    pub(super) fn open(target: &Path) -> Result<Self> {
        let abs: PathBuf = std::path::absolute(target)?.components().collect();
        if footnote_core::is_link(&abs) {
            bail!(
                "target directory must not be a symlink or junction: {}",
                target.display()
            );
        }
        check_target_no_links(&abs)?;
        if !abs.is_dir() {
            bail!("not a directory: {}", target.display());
        }
        let root = std::fs::canonicalize(&abs)?;
        Ok(Self {
            target: target.to_path_buf(),
            root,
            inventory: OnceCell::new(),
            reads: Cell::new(0),
            reads_truncated: Cell::new(false),
            cache: RefCell::new(BTreeMap::new()),
            ci_files: OnceCell::new(),
            automation_files: OnceCell::new(),
            git: OnceCell::new(),
            graph: OnceCell::new(),
        })
    }

    /// Resolve a repo-relative path inside `self.root`, rejecting traversal and links.
    #[must_use]
    pub(super) fn abs(&self, rel: &str) -> Option<PathBuf> {
        if rel.is_empty() {
            return None;
        }
        let p = Path::new(rel);
        if !p.components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        let joined = self.root.join(p);
        footnote_core::no_links(&joined).ok()?;
        Some(joined)
    }

    #[must_use]
    pub(super) fn regular_size(&self, rel: &str) -> Option<u64> {
        let abs = self.abs(rel)?;
        let meta = std::fs::symlink_metadata(&abs).ok()?;
        meta.is_file().then_some(meta.len())
    }

    pub(super) fn read_text(&self, rel: &str) -> Option<Rc<str>> {
        if let Some(cached) = self.cache.borrow().get(rel) {
            return cached.clone();
        }
        let loaded = self.load_text_uncached(rel);
        self.cache
            .borrow_mut()
            .insert(rel.to_string(), loaded.clone());
        loaded
    }

    fn load_text_uncached(&self, rel: &str) -> Option<Rc<str>> {
        let abs = self.abs(rel)?;
        let pre = std::fs::symlink_metadata(&abs).ok()?;
        if !pre.is_file() || footnote_core::is_link_meta(&pre) {
            return None;
        }
        if self.reads.get() >= MAX_READS {
            self.reads_truncated.set(true);
            return None;
        }
        self.reads.set(self.reads.get() + 1);
        let file = footnote_core::state::open_regular_read(&abs).ok()?;
        let mut buf = Vec::new();
        file.take(MAX_FILE_BYTES).read_to_end(&mut buf).ok()?;
        if buf.contains(&0) {
            return None;
        }
        let text: Rc<str> = Rc::from(String::from_utf8_lossy(&buf).into_owned());
        Some(text)
    }

    pub(super) fn dir_files(&self, dir: &str, exts: &[&str], limit: usize) -> Vec<String> {
        let Some(abs_dir) = self.abs(dir) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&abs_dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if footnote_core::is_link(&path) {
                continue;
            }
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !exts.is_empty() {
                let ext = Path::new(&name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                if !ext.is_some_and(|e| exts.iter().any(|want| *want == e)) {
                    continue;
                }
            }
            out.push(format!("{dir}/{name}"));
        }
        out.sort();
        out.truncate(limit);
        out
    }

    pub(super) fn ci_files(&self) -> &[String] {
        self.ci_files.get_or_init(|| {
            let mut out = Vec::new();
            out.push(CI_FIXED[0].to_string());
            out.extend(self.dir_files(".github/workflows", &["yml", "yaml"], MAX_SCRIPTS_SCANNED));
            out.extend(CI_FIXED[1..].iter().map(|s| (*s).to_string()));
            out
        })
    }

    pub(super) fn automation_files(&self) -> &[String] {
        self.automation_files.get_or_init(|| {
            let mut out = self.ci_files().to_vec();
            out.extend(HOOKS.iter().map(|s| (*s).to_string()));
            out.extend(TASKS.iter().map(|s| (*s).to_string()));
            out.extend(self.dir_files(
                "scripts",
                &["sh", "ps1", "py", "mjs", "js"],
                MAX_SCRIPTS_SCANNED,
            ));
            out
        })
    }

    pub(super) fn probe_root_test_file(&self, pred: impl Fn(&str) -> bool) -> Option<String> {
        for dir in ["tests", "test", "__tests__"] {
            let Some(abs_dir) = self.abs(dir) else {
                continue;
            };
            if !std::fs::symlink_metadata(&abs_dir).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let mut builder = WalkBuilder::new(&abs_dir);
            builder
                .follow_links(false)
                .hidden(false)
                .git_ignore(true)
                .git_global(false)
                .git_exclude(false)
                .ignore(false)
                .parents(false)
                .require_git(false)
                .max_depth(Some(4))
                .sort_by_file_name(|a, b| a.cmp(b));
            builder
                .filter_entry(|entry| entry.depth() == 0 || !footnote_core::is_link(entry.path()));

            let mut inspected = 0usize;
            for entry in builder.build().flatten() {
                if entry.depth() == 0 || !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                inspected += 1;
                if inspected > PROBE_TEST_LIMIT {
                    break;
                }
                let Ok(rel_path) = entry.path().strip_prefix(&self.root) else {
                    continue;
                };
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.len() == 0 {
                    continue;
                }
                let rel = footnote_core::portable(rel_path);
                if pred(&rel) {
                    return Some(rel);
                }
            }
        }
        None
    }

    /// Fill the three slow facts every assessment needs, the file walk, the git reads and the code graph check, at once
    /// instead of one after the other (#955). `Ctx` is single-threaded, so the graph check runs on a `Ctx` of its own and
    /// only its answer is kept; a fact whose thread failed is computed on first use as before.
    pub(super) fn prefetch(&self) {
        let (root, target) = (&self.root, &self.target);
        let (inventory, git, graph) = std::thread::scope(|scope| {
            let git = scope.spawn(|| load_git_facts(root));
            let graph = scope.spawn(|| Ctx::open(target).ok().map(|c| query_code_graph(&c)));
            let inventory = walk_inventory(root);
            (inventory, git.join().ok(), graph.join().ok().flatten())
        });
        let _ = self.inventory.set(inventory);
        if let Some(git) = git {
            let _ = self.git.set(git);
        }
        if let Some(graph) = graph {
            let _ = self.graph.set(graph);
        }
    }

    pub(super) fn inventory(&self) -> &(Vec<(String, u64)>, bool) {
        self.inventory.get_or_init(|| walk_inventory(&self.root))
    }

    pub(super) fn files(&self) -> &[(String, u64)] {
        &self.inventory().0
    }

    pub(super) fn truncated(&self) -> bool {
        self.inventory().1
    }

    pub(super) fn git(&self) -> &GitFacts {
        self.git.get_or_init(|| load_git_facts(&self.root))
    }

    pub(super) fn graph_check(&self) -> &(&'static str, Finding) {
        self.graph.get_or_init(|| query_code_graph(self))
    }
}

fn walk_inventory(root: &Path) -> (Vec<(String, u64)>, bool) {
    let mut builder = WalkBuilder::new(root);
    builder
        .follow_links(false)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false)
        .require_git(false)
        .max_depth(Some(MAX_DEPTH))
        .sort_by_file_name(|a, b| a.cmp(b));
    builder.filter_entry(|entry| {
        if entry.depth() == 0 {
            return true;
        }
        if footnote_core::is_link(entry.path()) {
            return false;
        }
        if entry.file_type().is_some_and(|ft| ft.is_dir())
            && let Some(name) = entry.file_name().to_str()
        {
            if SKIP_DIRS_ANY_DEPTH.contains(&name) {
                return false;
            }
            if entry.depth() == 1 && SKIP_DIRS_ROOT_ONLY.contains(&name) {
                return false;
            }
        }
        true
    });

    let mut files = Vec::new();
    let mut truncated = false;
    for entry in builder.build().flatten() {
        if entry.depth() == 0 || !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if files.len() >= MAX_FILES {
            truncated = true;
            break;
        }
        files.push((footnote_core::portable(rel), meta.len()));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    (files, truncated)
}

#[must_use]
fn strip_windows_extended_prefix(s: &str) -> String {
    let b = s.as_bytes();
    if b.get(..4) == Some(b"//?/".as_slice()) {
        if b.len() > 8
            && b.get(4..8)
                .is_some_and(|tag| tag.eq_ignore_ascii_case(b"UNC/"))
        {
            return format!("//{}", &s[8..]);
        }
        if b.get(4).is_some_and(u8::is_ascii_alphabetic)
            && b.get(5) == Some(&b':')
            && b.get(6) == Some(&b'/')
        {
            return s[4..].to_string();
        }
    }
    s.to_string()
}

#[must_use]
pub(super) fn display_root_str(portable: &str, strip_win_verbatim: bool) -> String {
    let mut s = if strip_win_verbatim {
        strip_windows_extended_prefix(portable)
    } else {
        portable.to_string()
    };
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    while s.len() > 1 && s.ends_with('/') && !s.ends_with(":/") {
        s.pop();
    }
    if s.is_empty() { ".".to_string() } else { s }
}

#[must_use]
pub(super) fn display_root(path: &Path) -> String {
    #[cfg(windows)]
    let strip_verbatim = true;
    #[cfg(not(windows))]
    let strip_verbatim = false;
    display_root_str(&footnote_core::portable(path), strip_verbatim)
}

#[must_use]
pub(super) fn cite(rel: &str, line: usize) -> String {
    format!("{rel}:{line}")
}

#[must_use]
pub(super) fn first_non_blank_line(text: &str) -> Option<usize> {
    text.split('\n')
        .enumerate()
        .find(|(_, line)| !line.trim_end_matches('\r').trim().is_empty())
        .map(|(i, _)| i + 1)
}

pub(super) fn first_line(ctx: &Ctx, rel: &str, pred: impl Fn(&str) -> bool) -> Option<usize> {
    let text = ctx.read_text(rel)?;
    text.split('\n')
        .enumerate()
        .find(|(_, raw)| pred(raw.trim_end_matches('\r')))
        .map(|(i, _)| i + 1)
}

pub(super) fn first_file_in<S: AsRef<str>>(ctx: &Ctx, candidates: &[S]) -> Option<(String, usize)> {
    for rel in candidates {
        let rel = rel.as_ref();
        if let Some(text) = ctx.read_text(rel)
            && let Some(line) = first_non_blank_line(&text)
        {
            return Some((rel.to_string(), line));
        }
    }
    None
}

#[must_use]
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[must_use]
pub(super) fn is_comment_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('#') || trimmed.starts_with("//")
}

#[must_use]
pub(super) fn has_token(line: &str, tok: &str) -> bool {
    if tok.is_empty() {
        return false;
    }
    let bytes = line.as_bytes();
    let tok_bytes = tok.as_bytes();
    let starts_ident = is_ident_byte(tok_bytes[0]);
    let starts_dash = tok_bytes[0] == b'-';
    let ends_ident = is_ident_byte(tok_bytes[tok_bytes.len() - 1]);

    let mut start = 0;
    while let Some(rel_idx) = line[start..].find(tok) {
        let idx = start + rel_idx;
        let end = idx + tok.len();
        let left_ok = if idx == 0 {
            true
        } else if starts_ident || starts_dash {
            !is_ident_byte(bytes[idx - 1]) && bytes[idx - 1] != b'-'
        } else {
            true
        };
        let right_ok = if end == bytes.len() || !ends_ident {
            true
        } else {
            !is_ident_byte(bytes[end]) && bytes[end] != b'-'
        };
        if left_ok && right_ok {
            return true;
        }
        start = idx + line[idx..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

pub(super) fn token_line<S: AsRef<str>>(
    ctx: &Ctx,
    files: &[S],
    tokens: &[&'static str],
) -> Option<(String, usize, &'static str)> {
    for rel in files {
        let rel = rel.as_ref();
        let Some(text) = ctx.read_text(rel) else {
            continue;
        };
        for (i, raw) in text.split('\n').enumerate() {
            let line = raw.trim_end_matches('\r');
            if is_comment_line(line) {
                continue;
            }
            for &tok in tokens {
                if has_token(line, tok) {
                    return Some((rel.to_string(), i + 1, tok));
                }
            }
        }
    }
    None
}

/// Scan a top-level JSON object for keys directly inside one of `sections`,
/// returning the first matching key's 1-based line number and classified value.
pub(super) fn json_section_key<T>(
    text: &str,
    sections: &[&str],
    mut classify: impl FnMut(&str) -> Option<T>,
) -> Option<(usize, T)> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut brace_depth = 0usize;
    let mut pending_section = false;
    let mut in_section = false;

    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b'{' => {
                brace_depth += 1;
                if brace_depth == 2 {
                    in_section = pending_section;
                    pending_section = false;
                }
                i += 1;
            }
            b'}' => {
                if brace_depth == 2 {
                    in_section = false;
                }
                brace_depth = brace_depth.saturating_sub(1);
                pending_section = false;
                i += 1;
            }
            b'"' => {
                let start_line = line;
                let str_start = i + 1;
                i = str_start;
                let mut escaped = false;
                let mut str_end = str_start;
                while i < bytes.len() {
                    let b = bytes[i];
                    if b == b'\n' {
                        line += 1;
                    }
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        str_end = i;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let raw_str = &text[str_start..str_end];
                let mut j = i;
                let mut look_line = line;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
                    if bytes[j] == b'\n' {
                        look_line += 1;
                    }
                    j += 1;
                }
                if bytes.get(j) == Some(&b':') {
                    i = j + 1;
                    line = look_line;
                    if brace_depth == 1 {
                        pending_section = sections.contains(&raw_str);
                    } else if brace_depth == 2
                        && in_section
                        && let Some(found) = classify(raw_str)
                    {
                        return Some((start_line, found));
                    }
                } else if brace_depth == 1 {
                    pending_section = false;
                }
            }
            _ => {
                if brace_depth == 1 {
                    pending_section = false;
                }
                i += 1;
            }
        }
    }
    None
}

#[must_use]
fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, b) in line.bytes().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

#[must_use]
fn unquote_toml_key(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn split_toml_dotted(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut start = 0;
    for (idx, b) in s.bytes().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'.' => {
                    parts.push(unquote_toml_key(&s[start..idx]));
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    parts.push(unquote_toml_key(&s[start..]));
    parts
}

enum TomlHeader<'a> {
    ArrayTable,
    Table(Vec<&'a str>),
}

fn parse_toml_header(line: &str) -> Option<TomlHeader<'_>> {
    let t = strip_toml_comment(line).trim();
    if t.starts_with("[[") && t.ends_with("]]") {
        return Some(TomlHeader::ArrayTable);
    }
    if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        return Some(TomlHeader::Table(split_toml_dotted(&t[1..t.len() - 1])));
    }
    None
}

fn update_toml_delimiters(s: &str, braces: &mut usize, brackets: &mut usize) {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for b in s.bytes() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'{' => *braces += 1,
                b'}' => *braces = braces.saturating_sub(1),
                b'[' => *brackets += 1,
                b']' => *brackets = brackets.saturating_sub(1),
                _ => {}
            }
        }
    }
}

fn scan_toml_strings<'a>(s: &'a str, mut on_str: impl FnMut(&'a str)) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let start = i + 1;
                i = start;
                let mut escaped = false;
                while i < bytes.len() {
                    if escaped {
                        escaped = false;
                    } else if bytes[i] == b'\\' {
                        escaped = true;
                    } else if bytes[i] == b'"' {
                        on_str(&s[start..i]);
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'\'' => {
                let start = i + 1;
                i = start;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        on_str(&s[start..i]);
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

#[must_use]
fn is_cargo_dep_segment(seg: &str) -> bool {
    matches!(
        seg,
        "dependencies" | "dev-dependencies" | "build-dependencies"
    )
}

fn cargo_toml_dep_line(text: &str, deps: &[&'static str]) -> Option<(usize, &'static str)> {
    let mut in_deps = false;
    let mut braces = 0usize;
    let mut brackets = 0usize;
    for (i, raw) in text.split('\n').enumerate() {
        let cleaned = strip_toml_comment(raw.trim_end_matches('\r')).trim();
        if cleaned.is_empty() {
            continue;
        }
        if braces == 0
            && brackets == 0
            && let Some(header) = parse_toml_header(cleaned)
        {
            match header {
                TomlHeader::ArrayTable => in_deps = false,
                TomlHeader::Table(segs) => {
                    if segs.last().is_some_and(|s| is_cargo_dep_segment(s)) {
                        in_deps = true;
                    } else if segs.len() >= 2 && is_cargo_dep_segment(segs[segs.len() - 2]) {
                        in_deps = false;
                        let name = segs[segs.len() - 1];
                        if let Some(&dep) = deps.iter().find(|&&d| d == name) {
                            return Some((i + 1, dep));
                        }
                    } else {
                        in_deps = false;
                    }
                }
            }
            continue;
        }
        if !in_deps {
            continue;
        }
        if braces == 0
            && brackets == 0
            && let Some((lhs, _)) = cleaned.split_once('=')
        {
            let parts = split_toml_dotted(lhs);
            if let Some(&key) = parts.first()
                && let Some(&dep) = deps.iter().find(|&&d| d == key)
            {
                return Some((i + 1, dep));
            }
        }
        update_toml_delimiters(cleaned, &mut braces, &mut brackets);
    }
    None
}

fn package_json_dep_line(text: &str, deps: &[&'static str]) -> Option<(usize, &'static str)> {
    const DEP_SECTIONS: &[&str] = &[
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ];
    json_section_key(text, DEP_SECTIONS, |key| {
        deps.iter().copied().find(|&dep| {
            if dep.ends_with('/') {
                key.starts_with(dep)
            } else {
                key == dep
            }
        })
    })
}

#[must_use]
fn match_python_pkg(pkg: &str, deps: &[&'static str]) -> Option<&'static str> {
    if pkg.is_empty() {
        return None;
    }
    // Prefer exact match before prefix match so `opentelemetry-api` reports itself rather than `opentelemetry`.
    if let Some(&dep) = deps.iter().find(|&&d| pkg.eq_ignore_ascii_case(d)) {
        return Some(dep);
    }
    deps.iter().copied().find(|&d| {
        d == "opentelemetry"
            && pkg.len() > d.len()
            && pkg.as_bytes()[..d.len()].eq_ignore_ascii_case(d.as_bytes())
            && pkg.as_bytes()[d.len()] == b'-'
    })
}

#[must_use]
fn python_req_pkg_name(spec: &str) -> Option<&str> {
    let trimmed = spec.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.starts_with('#') {
        return None;
    }
    let end = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        .count();
    if end == 0 {
        return None;
    }
    if let Some(&next) = trimmed.as_bytes().get(end)
        && !matches!(
            next,
            b' ' | b'\t' | b'=' | b'<' | b'>' | b'!' | b'~' | b'[' | b';' | b'#' | b'@' | b','
        )
    {
        return None;
    }
    Some(&trimmed[..end])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PyProjectSection {
    Other,
    Project,
    ProjectOptionalDeps,
    PoetryDeps,
}

fn pyproject_toml_dep_line(text: &str, deps: &[&'static str]) -> Option<(usize, &'static str)> {
    let mut section = PyProjectSection::Other;
    let mut in_dep_array = false;
    let mut braces = 0usize;
    let mut brackets = 0usize;

    for (i, raw) in text.split('\n').enumerate() {
        let cleaned = strip_toml_comment(raw.trim_end_matches('\r')).trim();
        if cleaned.is_empty() {
            continue;
        }
        if braces == 0
            && brackets == 0
            && let Some(header) = parse_toml_header(cleaned)
        {
            in_dep_array = false;
            section = match header {
                TomlHeader::ArrayTable => PyProjectSection::Other,
                TomlHeader::Table(segs) => {
                    if segs.as_slice() == ["project"] {
                        PyProjectSection::Project
                    } else if segs.as_slice() == ["project", "optional-dependencies"] {
                        PyProjectSection::ProjectOptionalDeps
                    } else if segs.len() >= 3
                        && segs[0] == "tool"
                        && segs[1] == "poetry"
                        && segs
                            .last()
                            .is_some_and(|s| matches!(*s, "dependencies" | "dev-dependencies"))
                    {
                        PyProjectSection::PoetryDeps
                    } else {
                        PyProjectSection::Other
                    }
                }
            };
            continue;
        }

        match section {
            PyProjectSection::Other => {}
            PyProjectSection::Project => {
                if in_dep_array {
                    let mut found = None;
                    scan_toml_strings(cleaned, |s| {
                        if found.is_none()
                            && let Some(pkg) = python_req_pkg_name(s)
                        {
                            found = match_python_pkg(pkg, deps);
                        }
                    });
                    if let Some(dep) = found {
                        return Some((i + 1, dep));
                    }
                    update_toml_delimiters(cleaned, &mut braces, &mut brackets);
                    in_dep_array = brackets > 0;
                } else if braces == 0
                    && brackets == 0
                    && let Some((lhs, rhs)) = cleaned.split_once('=')
                {
                    let key = unquote_toml_key(lhs);
                    if key == "dependencies" {
                        let mut found = None;
                        scan_toml_strings(rhs, |s| {
                            if found.is_none()
                                && let Some(pkg) = python_req_pkg_name(s)
                            {
                                found = match_python_pkg(pkg, deps);
                            }
                        });
                        if let Some(dep) = found {
                            return Some((i + 1, dep));
                        }
                        update_toml_delimiters(rhs, &mut braces, &mut brackets);
                        in_dep_array = brackets > 0;
                    } else {
                        update_toml_delimiters(rhs, &mut braces, &mut brackets);
                    }
                } else {
                    update_toml_delimiters(cleaned, &mut braces, &mut brackets);
                }
            }
            PyProjectSection::ProjectOptionalDeps => {
                let scan_target = if in_dep_array {
                    Some(cleaned)
                } else {
                    cleaned.split_once('=').map(|(_, rhs)| rhs)
                };
                if let Some(target) = scan_target {
                    let mut found = None;
                    scan_toml_strings(target, |s| {
                        if found.is_none()
                            && let Some(pkg) = python_req_pkg_name(s)
                        {
                            found = match_python_pkg(pkg, deps);
                        }
                    });
                    if let Some(dep) = found {
                        return Some((i + 1, dep));
                    }
                    update_toml_delimiters(target, &mut braces, &mut brackets);
                    in_dep_array = brackets > 0;
                }
            }
            PyProjectSection::PoetryDeps => {
                if braces == 0
                    && brackets == 0
                    && let Some((lhs, _)) = cleaned.split_once('=')
                {
                    let key = unquote_toml_key(lhs);
                    if let Some(dep) = match_python_pkg(key, deps) {
                        return Some((i + 1, dep));
                    }
                }
                update_toml_delimiters(cleaned, &mut braces, &mut brackets);
            }
        }
    }
    None
}

fn requirements_txt_dep_line(text: &str, deps: &[&'static str]) -> Option<(usize, &'static str)> {
    for (i, raw) in text.split('\n').enumerate() {
        let line = raw.trim_end_matches('\r');
        if let Some(pkg) = python_req_pkg_name(line)
            && let Some(dep) = match_python_pkg(pkg, deps)
        {
            return Some((i + 1, dep));
        }
    }
    None
}

#[must_use]
fn match_go_module(module: &str, deps: &[&'static str]) -> Option<&'static str> {
    deps.iter().copied().find(|&dep| {
        module
            .strip_prefix(dep)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

fn go_mod_dep_line(text: &str, deps: &[&'static str]) -> Option<(usize, &'static str)> {
    let mut in_require = false;
    for (i, raw) in text.split('\n').enumerate() {
        let no_comment = raw
            .trim_end_matches('\r')
            .split("//")
            .next()
            .unwrap_or("")
            .trim();
        if no_comment.is_empty() {
            continue;
        }
        if in_require {
            if no_comment == ")" {
                in_require = false;
                continue;
            }
            let body = no_comment.strip_suffix(')').unwrap_or(no_comment).trim();
            if let Some(module) = body.split_whitespace().next()
                && let Some(dep) = match_go_module(module, deps)
            {
                return Some((i + 1, dep));
            }
            if no_comment.ends_with(')') {
                in_require = false;
            }
            continue;
        }
        if let Some(rest) = no_comment.strip_prefix("require")
            && rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_whitespace() || c == '(')
        {
            let rest = rest.trim_start();
            if let Some(after_open) = rest.strip_prefix('(') {
                let closes = after_open.contains(')');
                let inner = after_open.split(')').next().unwrap_or("").trim();
                if let Some(module) = inner.split_whitespace().next()
                    && let Some(dep) = match_go_module(module, deps)
                {
                    return Some((i + 1, dep));
                }
                in_require = !closes;
            } else if let Some(module) = rest.split_whitespace().next()
                && let Some(dep) = match_go_module(module, deps)
            {
                return Some((i + 1, dep));
            }
        }
    }
    None
}

pub(super) fn manifest_dep_line(
    ctx: &Ctx,
    deps: &[&'static str],
) -> Option<(String, usize, &'static str)> {
    for &rel in MANIFESTS {
        let Some(text) = ctx.read_text(rel) else {
            continue;
        };
        let found = match rel {
            "Cargo.toml" => cargo_toml_dep_line(&text, deps),
            "package.json" => package_json_dep_line(&text, deps),
            "pyproject.toml" => pyproject_toml_dep_line(&text, deps),
            "requirements.txt" => requirements_txt_dep_line(&text, deps),
            "go.mod" => go_mod_dep_line(&text, deps),
            _ => None,
        };
        if let Some((line, dep)) = found {
            return Some((rel.to_string(), line, dep));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_text_uncached_reads_regular_files_and_rejects_links_and_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "outside").unwrap();
        std::fs::write(dir.path().join("ok.txt"), "hello world").unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();

        let link_dir = dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), &link_dir).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_dir)
                .arg(outside.path())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }

        let ctx = Ctx::open(dir.path()).unwrap();
        assert_eq!(ctx.read_text("ok.txt").as_deref(), Some("hello world"));
        assert_eq!(ctx.read_text("subdir"), None);
        assert_eq!(ctx.read_text("linked/secret.txt"), None);
    }

    #[test]
    fn resolve_macos_system_alias_only_rewrites_verified_prefixes() {
        let always_verified = |_alias: &Path, _canonical: &Path| true;
        let never_verified = |_alias: &Path, _canonical: &Path| false;

        assert_eq!(
            resolve_macos_system_alias(Path::new("/var/folders/x/repo"), always_verified),
            Some(PathBuf::from("/private/var/folders/x/repo"))
        );
        assert_eq!(
            resolve_macos_system_alias(Path::new("/tmp/repo"), always_verified),
            Some(PathBuf::from("/private/tmp/repo"))
        );
        assert_eq!(
            resolve_macos_system_alias(Path::new("/etc/app"), always_verified),
            Some(PathBuf::from("/private/etc/app"))
        );
        assert_eq!(
            resolve_macos_system_alias(Path::new("/var"), always_verified),
            Some(PathBuf::from("/private/var"))
        );
        assert_eq!(
            resolve_macos_system_alias(Path::new("/varnish/repo"), always_verified),
            None
        );
        assert_eq!(
            resolve_macos_system_alias(Path::new("/Users/dev/repo"), always_verified),
            None
        );
        assert_eq!(
            resolve_macos_system_alias(Path::new("/var/folders/x/repo"), never_verified),
            None
        );

        assert!(is_expected_alias_target(
            Path::new("private/var"),
            Path::new("/private/var")
        ));
        assert!(is_expected_alias_target(
            Path::new("/private/var"),
            Path::new("/private/var")
        ));
        assert!(!is_expected_alias_target(
            Path::new("/evil/var"),
            Path::new("/private/var")
        ));
        assert!(!is_expected_alias_target(
            Path::new("../private/var"),
            Path::new("/private/var")
        ));
        assert!(!is_expected_alias_target(
            Path::new("/private/tmp"),
            Path::new("/private/var")
        ));
    }
}
