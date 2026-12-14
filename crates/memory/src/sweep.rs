//! Stale-anchor sweeping and the reversible anchor actions.

use super::{
    ANCHORS, Connection, Context, HashMap, HashSet, KNOWN_ROOT_FILES, MAX_TEXT, MEMORY_SCOPE,
    OptionalExtension, PUBLIC_MEMORY, PathBuf, Result, Value, anchor, anchors_for_ids, bail,
    has_anchors, has_known_extension, has_table, hash, is_ident_part, is_valid_path_segment, json,
    lexical, live_memory_source, normalize_scope, params, retire, tags_for_ids, tags_of,
};
use crate::store_ops::ensure_write_tables;
use crate::write::{SaveBatch, ensure_memory_db, parse_remember_item, post_commit_enrich};

/// Reversible audit log for `--reanchor` operations (#86). Created on first write, like `memory_anchors`.
const ANCHOR_HISTORY: &str = "CREATE TABLE IF NOT EXISTS memory_anchor_history(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),old_anchor TEXT NOT NULL,new_anchor TEXT NOT NULL,had_new INTEGER NOT NULL DEFAULT 0,changed_at TEXT NOT NULL);CREATE INDEX IF NOT EXISTS memory_anchor_history_by_source ON memory_anchor_history(source_id,id)";

/// Kind of entry stored in `memory_anchors` (#86).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorKind {
    /// Repository-relative file or folder path (e.g. `src/clean.rs`, `Cargo.toml`).
    Path,
    /// Code symbol identifier or qualified path (e.g. `plan_merge`, `Pool::new`).
    Symbol,
    /// Non-code anchor never checked against files or the Code Graph (e.g. `#86`, `err:*`).
    NonCode,
}

impl AnchorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Symbol => "symbol",
            Self::NonCode => "non_code",
        }
    }
}

/// Classify a stored `memory_anchors` value as a repo-relative path, a code symbol, or a non-code reference (#86).
#[must_use]
pub fn classify_anchor(raw: &str) -> AnchorKind {
    let Some(a) = anchor(raw) else {
        return AnchorKind::NonCode;
    };
    if a.starts_with("err:") || a.contains("://") {
        return AnchorKind::NonCode;
    }
    if let Some(rest) = a.strip_prefix('#')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return AnchorKind::NonCode;
    }
    if a.contains('/') && !a.contains("::") {
        let trimmed = a.trim_end_matches('/');
        if !trimmed.is_empty()
            && !trimmed.starts_with('/')
            && !trimmed
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
            && !(trimmed.len() >= 2
                && trimmed.as_bytes()[0].is_ascii_alphabetic()
                && trimmed.as_bytes()[1] == b':')
        {
            return AnchorKind::Path;
        }
        return AnchorKind::NonCode;
    }
    if KNOWN_ROOT_FILES.contains(&a.as_str())
        || (is_valid_path_segment(&a) && has_known_extension(&a))
    {
        return AnchorKind::Path;
    }
    let sym = a.strip_suffix("()").unwrap_or(&a);
    if !sym.is_empty() && sym.len() <= 200 && sym.bytes().any(|b| b.is_ascii_alphabetic()) {
        let parts_ok = if sym.contains("::") {
            sym.split("::").all(is_ident_part)
        } else if sym.contains('.') {
            sym.split('.').all(is_ident_part)
        } else {
            is_ident_part(sym)
        };
        if parts_ok {
            return AnchorKind::Symbol;
        }
    }
    AnchorKind::NonCode
}

const SWEEP_SKIP_DIRS: &[&str] = &[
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
    "coverage",
];
const SWEEP_MAX_WALK_FILES: usize = 50_000;
const SWEEP_MAX_SHA_PROBES: usize = 200;
const SWEEP_MAX_SUGGESTIONS: usize = 3;

#[derive(Debug, Clone)]
struct GraphSymbol {
    path: String,
    scip: String,
    line: i64,
}

/// Snapshot of a repository's live file tree and optional Code Graph (`footnote-code`) database
/// used by the deterministic stale-anchor sweeper (#86). Pure Rust; never spawns `git.exe`.
#[derive(Debug)]
pub struct RepoAnchorContext {
    pub root: PathBuf,
    pub live_files: Vec<String>,
    live_file_set: HashSet<String>,
    by_basename: HashMap<String, Vec<String>>,
    pub has_code_graph: bool,
    pub code_graph_origin: Option<String>,
    graph_files: HashMap<String, String>,
    symbols_by_name: HashMap<String, Vec<GraphSymbol>>,
    symbols_by_file: HashMap<String, Vec<String>>,
    module_files: HashMap<String, Vec<String>>,
    disk_sha_cache: std::cell::RefCell<HashMap<String, Option<String>>>,
    disk_text_cache: std::cell::RefCell<HashMap<String, Option<String>>>,
}

fn walk_repo_files(root: &std::path::Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel_prefix)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<(std::path::PathBuf, String, std::fs::FileType)> = Vec::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if ft.is_dir() && SWEEP_SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            children.push((entry.path(), name, ft));
        }
        children.sort_by(|a, b| a.1.cmp(&b.1));
        for (path, name, ft) in children {
            let rel = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            if ft.is_dir() {
                stack.push((path, rel));
            } else if ft.is_file() {
                files.push(rel);
                if files.len() >= SWEEP_MAX_WALK_FILES {
                    files.sort_unstable();
                    return files;
                }
            }
        }
    }
    files.sort_unstable();
    files
}

fn is_safe_repo_rel_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && !path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        && !(path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':')
}

fn contains_identifier_token(text: &str, ident: &str) -> bool {
    if ident.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(ident) {
        let start = search_from + rel;
        let end = start + ident.len();
        let left_ok =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let right_ok =
            end >= bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if left_ok && right_ok {
            return true;
        }
        search_from = end;
    }
    false
}

/// Call `f(start, end)` with the byte span of each code token of `s` (split on non-alphanumerics and
/// camel-case boundaries). The token text is `s[start..end]` lowercased; spans are byte offsets, so a
/// span also indexes `s.to_ascii_lowercase()`.
fn for_each_code_token_span(s: &str, mut f: impl FnMut(usize, usize)) {
    let b = s.as_bytes();
    let mut start: Option<usize> = None;
    for (i, &c) in b.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if let Some(st) = start.take() {
                f(st, i);
            }
            continue;
        }
        if let Some(st) = start
            && c.is_ascii_uppercase()
        {
            let prev_lower = b[i - 1].is_ascii_lowercase();
            let next_lower = b.get(i + 1).is_some_and(u8::is_ascii_lowercase);
            if prev_lower || (b[i - 1].is_ascii_uppercase() && next_lower) {
                f(st, i);
                start = None;
            }
        }
        start.get_or_insert(i);
    }
    if let Some(st) = start {
        f(st, b.len());
    }
}

fn char_bigrams(s: &str) -> HashSet<(char, char)> {
    let mut out = HashSet::new();
    fill_bigrams(&mut out, s);
    out
}

/// Add the adjacent `(char, char)` pairs of `s` (already ASCII-lowercased by the caller) to `out`.
fn fill_bigrams(out: &mut HashSet<(char, char)>, s: &str) {
    let mut prev: Option<char> = None;
    for c in s.chars() {
        if let Some(p) = prev {
            out.insert((p, c));
        }
        prev = Some(c);
    }
}

/// Reused buffers for scoring one candidate, so the per-candidate loop does not allocate.
#[derive(Default)]
struct SimilarityScratch {
    low: String,
    spans: Vec<(usize, usize)>,
    bigrams: HashSet<(char, char)>,
}

/// One side of `identifier_similarity` computed once (lowercase, tokens, bigrams), then scored
/// against many candidates. Scores equal the former two-argument `identifier_similarity(raw, b)`.
struct PreparedIdentifier<'a> {
    raw: &'a str,
    low: String,
    tokens: HashSet<String>,
    bigrams: HashSet<(char, char)>,
    scratch: std::cell::RefCell<SimilarityScratch>,
}

impl<'a> PreparedIdentifier<'a> {
    fn new(raw: &'a str) -> Self {
        let low = raw.to_ascii_lowercase();
        let mut tokens = HashSet::new();
        for_each_code_token_span(raw, |a, e| {
            tokens.insert(low[a..e].to_string());
        });
        let bigrams = char_bigrams(&low);
        Self {
            raw,
            low,
            tokens,
            bigrams,
            scratch: std::cell::RefCell::default(),
        }
    }

    /// Exact similarity of the prepared identifier to `b`.
    #[cfg(test)]
    fn similarity(&self, b: &str) -> u32 {
        self.similarity_at_least(b, 0).unwrap_or(0)
    }

    /// `Some(exact score)`, or `None` when an upper bound proves the score is below `floor`.
    /// A `Some` score may still be below `floor`; callers re-check it.
    fn similarity_at_least(&self, b: &str, floor: u32) -> Option<u32> {
        if self.raw == b {
            return Some(1000);
        }
        if self.low.len() == b.len() && self.low.eq_ignore_ascii_case(b) {
            return Some(950);
        }
        let mut guard = self.scratch.borrow_mut();
        let SimilarityScratch {
            low,
            spans,
            bigrams,
        } = &mut *guard;
        low.clear();
        low.push_str(b);
        low.make_ascii_lowercase();
        spans.clear();
        for_each_code_token_span(b, |a, e| spans.push((a, e)));
        spans.sort_unstable_by(|x, y| low[x.0..x.1].cmp(&low[y.0..y.1]));
        spans.dedup_by(|x, y| low[x.0..x.1] == low[y.0..y.1]);
        let tok_score = if self.tokens.is_empty() || spans.is_empty() {
            0
        } else {
            let inter = spans
                .iter()
                .filter(|s| self.tokens.contains(&low[s.0..s.1]))
                .count() as u32;
            let union = self.tokens.len() as u32 + spans.len() as u32 - inter;
            (inter * 600) / union.max(1)
        };
        let affix_bonus = if self.low.len() >= 4
            && low.len() >= 4
            && (self.low.starts_with(low.as_str())
                || low.starts_with(self.low.as_str())
                || self.low.ends_with(low.as_str())
                || low.ends_with(self.low.as_str()))
        {
            150
        } else {
            0
        };
        // `b` has at most `chars - 1` distinct bigrams; the Jaccard overlap is bounded by that.
        let b_bigram_cap = low.chars().count().saturating_sub(1) as u32;
        let target_bigrams = self.bigrams.len() as u32;
        let bigram_ceiling = if target_bigrams == 0 || b_bigram_cap == 0 {
            0
        } else {
            (target_bigrams.min(b_bigram_cap) * 300) / target_bigrams
        };
        if tok_score + affix_bonus + bigram_ceiling < floor {
            return None;
        }
        bigrams.clear();
        fill_bigrams(bigrams, low);
        let bigram_score = if self.bigrams.is_empty() || bigrams.is_empty() {
            0
        } else {
            let inter = self.bigrams.iter().filter(|g| bigrams.contains(*g)).count() as u32;
            let union = target_bigrams + bigrams.len() as u32 - inter;
            (inter * 300) / union.max(1)
        };
        Some(tok_score + bigram_score + affix_bonus)
    }
}

fn path_ext(p: &str) -> &str {
    let base = p.rsplit('/').next().unwrap_or(p);
    base.rsplit_once('.').map_or("", |(_, ext)| ext)
}

fn path_stem(p: &str) -> &str {
    let base = p.rsplit('/').next().unwrap_or(p);
    base.rsplit_once('.').map_or(base, |(stem, _)| stem)
}

fn path_parent(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn scip_matches_qualifier(scip: &str, qualifier: &str) -> bool {
    // True when `qualifier` occurs in `scip` with a separator byte on each side. Both sets are ASCII,
    // so checking single bytes next to each occurrence equals the old `format!` needle search.
    let bytes = scip.as_bytes();
    let mut from = 0;
    while let Some(pos) = scip[from..].find(qualifier) {
        let start = from + pos;
        let end = start + qualifier.len();
        if end >= bytes.len() {
            return false; // no later occurrence has a byte after it
        }
        if start > 0
            && matches!(bytes[start - 1], b'/' | b' ' | b'#' | b'.' | b':' | b'`')
            && matches!(bytes[end], b'/' | b'#' | b'.' | b':' | b'`')
        {
            return true;
        }
        // Step one char so overlapping occurrences are still seen.
        from = start + scip[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn path_matches_qualifier(path: &str, qualifier: &str) -> bool {
    let q_low = qualifier.to_ascii_lowercase();
    if path_stem(path).eq_ignore_ascii_case(&q_low) {
        return true;
    }
    path.split('/').any(|seg| {
        seg.eq_ignore_ascii_case(&q_low) || seg.replace('-', "_").eq_ignore_ascii_case(&q_low)
    })
}

fn parse_symbol_anchor(raw: &str) -> (Vec<&str>, &str) {
    let sym = raw.strip_suffix("()").unwrap_or(raw);
    let parts: Vec<&str> = if sym.contains("::") {
        sym.split("::").collect()
    } else if sym.contains('.') {
        sym.split('.').collect()
    } else {
        vec![sym]
    };
    let tail = parts.last().copied().unwrap_or(sym);
    let qualifiers = parts[..parts.len().saturating_sub(1)]
        .iter()
        .copied()
        .filter(|q| !matches!(*q, "crate" | "self" | "super" | "this"))
        .collect();
    (qualifiers, tail)
}

#[derive(Debug, Clone)]
enum AnchorCheck {
    Live { resolved_paths: Vec<String> },
    Stale { reason: &'static str },
    SkippedNoGraph,
}

impl RepoAnchorContext {
    /// Load a repository's live file tree and (when present) read-only Code Graph index (#86).
    pub fn load(root: &std::path::Path, code_db: Option<&std::path::Path>) -> Result<Self> {
        anyhow::ensure!(
            root.is_dir(),
            "repository folder does not exist: {}",
            root.display()
        );
        let live_files = walk_repo_files(root);
        let live_file_set: HashSet<String> = live_files.iter().cloned().collect();
        let mut by_basename: HashMap<String, Vec<String>> = HashMap::new();
        for p in &live_files {
            let base = p.rsplit('/').next().unwrap_or(p).to_string();
            by_basename.entry(base).or_default().push(p.clone());
        }
        let mut ctx = Self {
            root: root.to_path_buf(),
            live_files,
            live_file_set,
            by_basename,
            has_code_graph: false,
            code_graph_origin: None,
            graph_files: HashMap::new(),
            symbols_by_name: HashMap::new(),
            symbols_by_file: HashMap::new(),
            module_files: HashMap::new(),
            disk_sha_cache: std::cell::RefCell::new(HashMap::new()),
            disk_text_cache: std::cell::RefCell::new(HashMap::new()),
        };
        if let Some(db_path) = code_db
            && db_path.is_file()
        {
            ctx.load_code_graph(db_path)?;
        }
        Ok(ctx)
    }

    fn load_code_graph(&mut self, db_path: &std::path::Path) -> Result<()> {
        let c = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("cannot open code graph at {}", db_path.display()))?;
        if !has_table(&c, "files")? || !has_table(&c, "symbols")? {
            return Ok(());
        }
        if has_table(&c, "meta")? {
            self.code_graph_origin = c
                .query_row("SELECT value FROM meta WHERE key='origin'", [], |r| {
                    r.get(0)
                })
                .optional()?;
        }
        let mut file_id_to_path: HashMap<i64, String> = HashMap::new();
        {
            let mut stmt = c.prepare("SELECT id, path, sha256 FROM files")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (id, raw_path, sha) = row?;
                let norm = raw_path.replace('\\', "/");
                let norm = norm.trim_start_matches("./").to_string();
                file_id_to_path.insert(id, norm.clone());
                self.graph_files.insert(norm, sha);
            }
        }
        {
            let mut stmt = c.prepare(
                "SELECT name, kind, scip, file_id, coalesce(line, 0)
                 FROM symbols
                 WHERE file_id IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            for row in rows {
                let (name, kind, scip, file_id, line) = row?;
                let Some(path) = file_id_to_path.get(&file_id).cloned() else {
                    continue;
                };
                // Duplicates and order are fixed by the sort + dedup passes below.
                if kind == "module" {
                    self.module_files.entry(name).or_default().push(path);
                    continue;
                }
                self.symbols_by_file
                    .entry(path.clone())
                    .or_default()
                    .push(name.clone());
                self.symbols_by_name
                    .entry(name)
                    .or_default()
                    .push(GraphSymbol { path, scip, line });
            }
        }
        for syms in self.symbols_by_name.values_mut() {
            syms.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
        }
        for names in self.symbols_by_file.values_mut() {
            names.sort_unstable();
            names.dedup();
        }
        for paths in self.module_files.values_mut() {
            paths.sort_unstable();
            paths.dedup();
        }
        self.has_code_graph = true;
        Ok(())
    }

    fn path_exists(&self, rel: &str) -> bool {
        if !is_safe_repo_rel_path(rel) {
            return false;
        }
        if self.live_file_set.contains(rel) {
            return true;
        }
        self.root.join(rel).exists()
    }

    fn disk_sha(&self, rel: &str) -> Option<String> {
        if let Some(cached) = self.disk_sha_cache.borrow().get(rel) {
            return cached.clone();
        }
        let val = is_safe_repo_rel_path(rel)
            .then(|| std::fs::read(self.root.join(rel)).ok().map(|b| hash(&b)))
            .flatten();
        self.disk_sha_cache
            .borrow_mut()
            .insert(rel.to_string(), val.clone());
        val
    }

    /// Run `f` on the cached text of `rel` (`None` when unreadable) without cloning the file.
    fn disk_text<R>(&self, rel: &str, f: impl FnOnce(Option<&str>) -> R) -> R {
        if let Some(cached) = self.disk_text_cache.borrow().get(rel) {
            return f(cached.as_deref());
        }
        let val = is_safe_repo_rel_path(rel)
            .then(|| std::fs::read_to_string(self.root.join(rel)).ok())
            .flatten();
        let res = f(val.as_deref());
        self.disk_text_cache
            .borrow_mut()
            .insert(rel.to_string(), val);
        res
    }

    fn check_path(&self, rel: &str) -> AnchorCheck {
        if self.path_exists(rel) {
            AnchorCheck::Live {
                resolved_paths: vec![rel.to_string()],
            }
        } else {
            AnchorCheck::Stale {
                reason: "missing_path",
            }
        }
    }

    fn symbol_candidate_matches(&self, sym: &GraphSymbol, qualifiers: &[&str]) -> bool {
        qualifiers.iter().all(|q| {
            scip_matches_qualifier(&sym.scip, q)
                || path_matches_qualifier(&sym.path, q)
                || self
                    .symbols_by_file
                    .get(&sym.path)
                    .is_some_and(|names| names.iter().any(|n| n == q))
        })
    }

    fn check_symbol(&self, raw: &str) -> AnchorCheck {
        if !self.has_code_graph {
            return AnchorCheck::SkippedNoGraph;
        }
        let (qualifiers, tail) = parse_symbol_anchor(raw);
        let mut had_deleted_file = false;
        let mut had_modified_miss = false;
        let mut live_paths = Vec::new();

        if let Some(defs) = self.symbols_by_name.get(tail) {
            for sym in defs {
                if !self.symbol_candidate_matches(sym, &qualifiers) {
                    continue;
                }
                if !self.path_exists(&sym.path) {
                    had_deleted_file = true;
                    continue;
                }
                let graph_sha = self.graph_files.get(&sym.path).map(String::as_str);
                let modified = match graph_sha {
                    Some(gs) if gs.len() == 64 => self.disk_sha(&sym.path).as_deref() != Some(gs),
                    _ => false,
                };
                if modified {
                    let present = self.disk_text(&sym.path, |t| {
                        t.is_some_and(|t| contains_identifier_token(t, tail))
                    });
                    if !present {
                        had_modified_miss = true;
                        continue;
                    }
                }
                if !live_paths.contains(&sym.path) {
                    live_paths.push(sym.path.clone());
                }
            }
        }

        if live_paths.is_empty()
            && qualifiers.is_empty()
            && let Some(mod_paths) = self.module_files.get(tail)
        {
            for p in mod_paths {
                if self.path_exists(p) && !live_paths.contains(p) {
                    live_paths.push(p.clone());
                }
            }
        }

        if !live_paths.is_empty() {
            live_paths.sort_unstable();
            return AnchorCheck::Live {
                resolved_paths: live_paths,
            };
        }
        let reason = if had_modified_miss {
            "symbol_removed_in_modified_file"
        } else if had_deleted_file {
            "symbol_file_deleted"
        } else {
            "missing_symbol"
        };
        AnchorCheck::Stale { reason }
    }

    fn push_path_suggestion(&self, out: &mut Vec<String>, missing: &str, cand: String) {
        if cand != missing
            && self.path_exists(&cand)
            && !out.contains(&cand)
            && out.len() < SWEEP_MAX_SUGGESTIONS
        {
            out.push(cand);
        }
    }

    fn suggest_path_renames(&self, missing: &str, live_symbol_paths: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();

        // 1. Code Graph bridge: files where this memory's still-live symbol anchors are defined.
        for p in live_symbol_paths {
            self.push_path_suggestion(&mut out, missing, p.clone());
        }
        if out.len() >= SWEEP_MAX_SUGGESTIONS {
            return out;
        }

        // 2. Code Graph symbol migration: if `missing` was in the graph, find live files defining its symbols.
        if let Some(old_syms) = self.symbols_by_file.get(missing) {
            let mut votes: HashMap<&str, usize> = HashMap::new();
            for name in old_syms {
                if let Some(defs) = self.symbols_by_name.get(name) {
                    for d in defs {
                        if d.path != missing && self.path_exists(&d.path) {
                            *votes.entry(d.path.as_str()).or_default() += 1;
                        }
                    }
                }
            }
            let mut ranked: Vec<(&str, usize)> = votes.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            for (p, _) in ranked {
                self.push_path_suggestion(&mut out, missing, p.to_string());
            }
        }
        if out.len() >= SWEEP_MAX_SUGGESTIONS {
            return out;
        }

        // 3. Exact content move via recorded Code Graph SHA-256 (bounded to same-extension files).
        let ext = path_ext(missing);
        if let Some(old_sha) = self.graph_files.get(missing).filter(|s| s.len() == 64) {
            let mut probes = 0usize;
            for cand in &self.live_files {
                if !ext.is_empty() && !path_ext(cand).eq_ignore_ascii_case(ext) {
                    continue;
                }
                probes += 1;
                if probes > SWEEP_MAX_SHA_PROBES {
                    break;
                }
                if self.disk_sha(cand).as_deref() == Some(old_sha.as_str()) {
                    self.push_path_suggestion(&mut out, missing, cand.clone());
                }
            }
        }
        if out.len() >= SWEEP_MAX_SUGGESTIONS {
            return out;
        }

        // 4. Exact basename match moved to another folder.
        let base = missing.rsplit('/').next().unwrap_or(missing);
        if let Some(same_base) = self.by_basename.get(base) {
            for p in same_base {
                self.push_path_suggestion(&mut out, missing, p.clone());
            }
        }
        if out.len() >= SWEEP_MAX_SUGGESTIONS {
            return out;
        }

        // 5. Stem/directory similarity across live files of the same extension.
        let missing_stem = PreparedIdentifier::new(path_stem(missing));
        let missing_dir = path_parent(missing);
        let mut scored: Vec<(u32, &String)> = Vec::new();
        for cand in &self.live_files {
            if cand == missing || out.contains(cand) {
                continue;
            }
            if !ext.is_empty() && !path_ext(cand).eq_ignore_ascii_case(ext) {
                continue;
            }
            let dir_bonus = if !missing_dir.is_empty() && path_parent(cand) == missing_dir {
                120
            } else {
                0
            };
            // A stem similarity below `320 - dir_bonus` can never reach the 320 cut-off.
            let Some(sim) = missing_stem.similarity_at_least(path_stem(cand), 320 - dir_bonus)
            else {
                continue;
            };
            let score = sim + dir_bonus;
            if score >= 320 {
                scored.push((score, cand));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        for (_, cand) in scored {
            self.push_path_suggestion(&mut out, missing, cand.clone());
            if out.len() >= SWEEP_MAX_SUGGESTIONS {
                break;
            }
        }
        out
    }

    fn suggest_symbol_renames(&self, missing: &str, focus_files: &[String]) -> Vec<String> {
        if !self.has_code_graph {
            return vec![];
        }
        let (qualifiers, tail) = parse_symbol_anchor(missing);
        let target = PreparedIdentifier::new(tail);
        let focus_set: HashSet<&str> = focus_files.iter().map(String::as_str).collect();
        let mut candidates: HashMap<String, (u32, bool)> = HashMap::new();

        for (name, defs) in &self.symbols_by_name {
            if name == tail {
                continue;
            }
            // Cheap name score first: every acceptance path needs at least 180, so only names that
            // reach it pay for the live-file and qualifier checks below.
            let Some(base_score) = target.similarity_at_least(name, 180) else {
                continue;
            };
            if base_score < 180 {
                continue;
            }
            let live_defs: Vec<&GraphSymbol> =
                defs.iter().filter(|d| self.path_exists(&d.path)).collect();
            if live_defs.is_empty() {
                continue;
            }
            let in_focus = live_defs
                .iter()
                .any(|d| focus_set.contains(d.path.as_str()));
            // Without focus or qualifiers the bar is 360, so a lower score cannot be accepted.
            if !in_focus && qualifiers.is_empty() && base_score < 360 {
                continue;
            }
            let qual_match = !qualifiers.is_empty()
                && live_defs
                    .iter()
                    .any(|d| self.symbol_candidate_matches(d, &qualifiers));
            let min_needed = if in_focus || qual_match { 180 } else { 360 };
            if base_score < min_needed {
                continue;
            }
            let total =
                base_score + if in_focus { 200 } else { 0 } + if qual_match { 150 } else { 0 };
            let label = if !qualifiers.is_empty() && qual_match {
                format!("{}::{name}", qualifiers.join("::"))
            } else {
                name.clone()
            };
            candidates
                .entry(label)
                .and_modify(|prev| {
                    if total > prev.0 {
                        *prev = (total, in_focus);
                    }
                })
                .or_insert((total, in_focus));
        }
        let mut ranked: Vec<(String, u32, bool)> = candidates
            .into_iter()
            .map(|(k, (s, f))| (k, s, f))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
        ranked
            .into_iter()
            .take(SWEEP_MAX_SUGGESTIONS)
            .map(|(name, _, _)| name)
            .collect()
    }
}

struct AnchoredMemoryRow {
    id: i64,
    kind: String,
    scope: String,
    observed_at: String,
    text: String,
    anchors: Vec<String>,
}

fn load_anchored_memories(c: &Connection, scopes: &[String]) -> Result<Vec<AnchoredMemoryRow>> {
    if !has_anchors(c)? || scopes.is_empty() {
        return Ok(vec![]);
    }
    let clean_scopes: Vec<String> = scopes
        .iter()
        .map(|s| normalize_scope(s))
        .filter(|s| !s.is_empty() && s != "personal")
        .collect();
    if clean_scopes.is_empty() {
        return Ok(vec![]);
    }
    let mut stmt = c.prepare(&format!(
        "SELECT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text, a.anchor
         FROM memory_anchors a
         JOIN sources s ON s.id=a.source_id
         JOIN memories m ON m.source_id=s.id
         JOIN chunks ch ON ch.source_id=s.id
         WHERE s.status='indexed'
           AND {PUBLIC_MEMORY}
           AND ({MEMORY_SCOPE}='global' OR {MEMORY_SCOPE} IN (SELECT value FROM json_each(?1)))
         ORDER BY {MEMORY_SCOPE}, ch.id, a.anchor"
    ))?;
    let rows = stmt.query_map([serde_json::to_string(&clean_scopes)?], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;
    let mut by_id: std::collections::BTreeMap<(String, i64), AnchoredMemoryRow> =
        std::collections::BTreeMap::new();
    for row in rows {
        let (id, kind, sc, observed_at, text, anc) = row?;
        let norm_sc = normalize_scope(&sc);
        // Defense in depth: never include personal or foreign project scopes.
        if norm_sc == "personal" || (norm_sc != "global" && !clean_scopes.contains(&norm_sc)) {
            continue;
        }
        let entry = by_id
            .entry((norm_sc.clone(), id))
            .or_insert_with(|| AnchoredMemoryRow {
                id,
                kind,
                scope: norm_sc,
                observed_at,
                text,
                anchors: Vec::new(),
            });
        if !entry.anchors.contains(&anc) {
            entry.anchors.push(anc);
        }
    }
    Ok(by_id.into_values().collect())
}

fn format_stale_actions(id: i64, first_stale: &str, first_suggestion: Option<&str>) -> Value {
    let target = first_suggestion.unwrap_or("<new-anchor>");
    json!({
        "reanchor": format!("footnote memory-clean --reanchor {id} --from {first_stale} --to {target}"),
        "supersede": format!("footnote memory-clean --supersede {id} --text \"<updated memory>\""),
        "archive": format!("footnote memory-clean --archive {id}"),
    })
}

const SWEEP_HOW_NO_PROJECTS: &str =
    "Nothing was changed. Pass `--root <repo>` or register a project to check code anchors.";
const SWEEP_HOW_REMEDIATE: &str = "Nothing was changed. Re-anchor with `footnote memory-clean --reanchor <id> --from <old> --to <new>` (undo with `--undo-reanchor <id>`), replace with `--supersede <id> --text \"...\"`, or soft-archive with `--archive <id>` (`footnote memory-restore <id>` brings archived or superseded memories back).";

/// Totals reported under `counts` by the stale-anchor sweep (#86).
#[derive(Debug, Default, PartialEq, Eq)]
struct SweepCounts {
    checked_memories: usize,
    checked_anchors: usize,
    stale_memories: usize,
    stale_anchors: usize,
    missing_paths: usize,
    missing_symbols: usize,
    skipped_symbols_no_graph: usize,
    skipped_non_code: usize,
}

impl SweepCounts {
    /// The `counts` object of a sweep report; the only place its keys are written.
    #[must_use]
    fn to_json(&self) -> Value {
        json!({
            "checked_memories": self.checked_memories,
            "checked_anchors": self.checked_anchors,
            "stale_memories": self.stale_memories,
            "stale_anchors": self.stale_anchors,
            "missing_paths": self.missing_paths,
            "missing_symbols": self.missing_symbols,
            "skipped_symbols_no_graph": self.skipped_symbols_no_graph,
            "skipped_non_code": self.skipped_non_code,
        })
    }
}

/// A sweep target: normalized project scope and its repository snapshot.
type SweepProject<'a> = (String, &'a RepoAnchorContext);

/// Load-stage output: the memories to check and their tags by chunk id.
struct SweepInput {
    rows: Vec<AnchoredMemoryRow>,
    tags: HashMap<i64, Vec<String>>,
}

/// Check-stage output for one memory.
#[derive(Debug, Default, PartialEq, Eq)]
struct RowAnchorCheck {
    live_anchors: Vec<String>,
    live_file_anchors: Vec<String>,
    live_symbol_paths: Vec<String>,
    stale: Vec<(String, AnchorKind, &'static str)>,
}

/// One stale anchor with its ranked rename suggestions.
#[derive(Debug, PartialEq, Eq)]
struct StaleAnchor {
    anchor: String,
    kind: AnchorKind,
    reason: &'static str,
    suggestions: Vec<String>,
}

impl StaleAnchor {
    #[must_use]
    fn into_json(self) -> Value {
        json!({
            "anchor": self.anchor,
            "kind": self.kind.as_str(),
            "reason": self.reason,
            "suggestions": self.suggestions,
        })
    }
}

/// Normalized sweep targets sorted by scope. Drops empty, `personal` and `global`; keeps duplicates.
#[must_use]
fn normalize_sweep_projects<'a>(
    projects: &[(&str, &'a RepoAnchorContext)],
) -> Vec<SweepProject<'a>> {
    let mut normalized: Vec<SweepProject<'a>> = projects
        .iter()
        .filter_map(|(name, ctx)| {
            let norm = normalize_scope(name);
            (!norm.is_empty() && norm != "personal" && norm != "global").then_some((norm, *ctx))
        })
        .collect();
    normalized.sort_by(|a, b| a.0.cmp(&b.0));
    normalized
}

/// The `projects_checked` array, one object per target in target order.
#[must_use]
fn projects_checked_json(normalized: &[SweepProject<'_>]) -> Vec<Value> {
    normalized
        .iter()
        .map(|(name, ctx)| {
            json!({
                "project": name,
                "root": footnote_core::portable(&ctx.root),
                "code_graph": ctx.has_code_graph,
                "code_graph_origin": ctx.code_graph_origin,
                "live_files": ctx.live_files.len(),
            })
        })
        .collect()
}

/// Repositories a memory of `scope` is checked against: all targets for `global`, the scope's own
/// target otherwise, none when the scope is not a target.
#[must_use]
fn targets_for_scope<'a, 'b>(
    scope: &str,
    all_targets: &'b [&'a RepoAnchorContext],
    ctx_by_project: &'b HashMap<&str, &'a RepoAnchorContext>,
) -> &'b [&'a RepoAnchorContext] {
    if scope == "global" {
        all_targets
    } else {
        ctx_by_project.get(scope).map_or(&[], std::slice::from_ref)
    }
}

/// Load stage: anchored public memories of the target scopes plus `global`, ordered by (scope, id),
/// with their tags.
fn load_sweep_input(c: &Connection, normalized: &[SweepProject<'_>]) -> Result<SweepInput> {
    let scopes: Vec<String> = normalized.iter().map(|(n, _)| n.clone()).collect();
    let rows = load_anchored_memories(c, &scopes)?;
    let row_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let tags = tags_for_ids(c, &row_ids)?;
    Ok(SweepInput { rows, tags })
}

/// Check a symbol anchor against each target in order: the first `Live` wins, otherwise the last
/// `Stale` reason, otherwise `SkippedNoGraph` (no target has a Code Graph).
#[must_use]
fn check_symbol_across(anc: &str, targets: &[&RepoAnchorContext]) -> AnchorCheck {
    let mut outcome = AnchorCheck::SkippedNoGraph;
    for ctx in targets {
        match ctx.check_symbol(anc) {
            live @ AnchorCheck::Live { .. } => return live,
            stale @ AnchorCheck::Stale { .. } => outcome = stale,
            AnchorCheck::SkippedNoGraph => {}
        }
    }
    outcome
}

/// Check stage: classify each anchor of one memory and check it against `targets`. Adds to
/// `skipped_non_code`, `checked_anchors` and `skipped_symbols_no_graph` only.
#[must_use]
fn check_row_anchors(
    anchors: &[String],
    targets: &[&RepoAnchorContext],
    counts: &mut SweepCounts,
) -> RowAnchorCheck {
    let mut out = RowAnchorCheck::default();
    for anc in anchors {
        match classify_anchor(anc) {
            AnchorKind::NonCode => counts.skipped_non_code += 1,
            AnchorKind::Path => {
                counts.checked_anchors += 1;
                let is_live = targets
                    .iter()
                    .any(|ctx| matches!(ctx.check_path(anc), AnchorCheck::Live { .. }));
                if is_live {
                    out.live_anchors.push(anc.clone());
                    out.live_file_anchors.push(anc.clone());
                } else {
                    out.stale
                        .push((anc.clone(), AnchorKind::Path, "missing_path"));
                }
            }
            AnchorKind::Symbol => match check_symbol_across(anc, targets) {
                AnchorCheck::SkippedNoGraph => counts.skipped_symbols_no_graph += 1,
                AnchorCheck::Live { resolved_paths } => {
                    counts.checked_anchors += 1;
                    for p in resolved_paths {
                        if !out.live_symbol_paths.contains(&p) {
                            out.live_symbol_paths.push(p);
                        }
                    }
                    out.live_anchors.push(anc.clone());
                }
                AnchorCheck::Stale { reason } => {
                    counts.checked_anchors += 1;
                    out.stale.push((anc.clone(), AnchorKind::Symbol, reason));
                }
            },
        }
    }
    out
}

/// The first `limit` distinct strings of `candidates`, in iteration order, stopping once `limit`
/// unique items are collected.
#[must_use]
fn collect_suggestions(candidates: impl IntoIterator<Item = String>, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(limit);
    for s in candidates {
        if !out.contains(&s) {
            out.push(s);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Suggest stage: rename suggestions for each stale anchor, in anchor order. Adds to
/// `stale_anchors`, `missing_paths` and `missing_symbols`.
#[must_use]
fn suggest_renames(
    stale: Vec<(String, AnchorKind, &'static str)>,
    live_file_anchors: Vec<String>,
    live_symbol_paths: &[String],
    targets: &[&RepoAnchorContext],
    counts: &mut SweepCounts,
) -> Vec<StaleAnchor> {
    let mut focus_files = live_file_anchors;
    for p in live_symbol_paths {
        if !focus_files.contains(p) {
            focus_files.push(p.clone());
        }
    }
    let mut out = Vec::with_capacity(stale.len());
    for (anchor, kind, reason) in stale {
        counts.stale_anchors += 1;
        let suggestions = match kind {
            AnchorKind::Path => {
                counts.missing_paths += 1;
                let found = collect_suggestions(
                    targets
                        .iter()
                        .flat_map(|ctx| ctx.suggest_path_renames(&anchor, live_symbol_paths)),
                    SWEEP_MAX_SUGGESTIONS,
                );
                for s in &found {
                    if !focus_files.contains(s) {
                        focus_files.push(s.clone());
                    }
                }
                found
            }
            AnchorKind::Symbol => {
                counts.missing_symbols += 1;
                collect_suggestions(
                    targets
                        .iter()
                        .flat_map(|ctx| ctx.suggest_symbol_renames(&anchor, &focus_files)),
                    SWEEP_MAX_SUGGESTIONS,
                )
            }
            AnchorKind::NonCode => Vec::new(),
        };
        out.push(StaleAnchor {
            anchor,
            kind,
            reason,
            suggestions,
        });
    }
    out
}

/// The `stale` entry of one memory that has at least one stale anchor.
#[must_use]
fn build_stale_entry(
    row: AnchoredMemoryRow,
    tags: &[String],
    checked: RowAnchorCheck,
    targets: &[&RepoAnchorContext],
    counts: &mut SweepCounts,
) -> Value {
    let RowAnchorCheck {
        live_anchors,
        live_file_anchors,
        live_symbol_paths,
        stale,
    } = checked;
    let stale_anchors = suggest_renames(
        stale,
        live_file_anchors,
        &live_symbol_paths,
        targets,
        counts,
    );
    let first = stale_anchors.first();
    let actions = format_stale_actions(
        row.id,
        first.map_or("", |s| s.anchor.as_str()),
        first
            .and_then(|s| s.suggestions.first())
            .map(String::as_str),
    );
    let stale_json: Vec<Value> = stale_anchors
        .into_iter()
        .map(StaleAnchor::into_json)
        .collect();
    json!({
        "id": row.id,
        "kind": row.kind,
        "scope": row.scope,
        "observed_at": row.observed_at,
        "tags": tags,
        "text": row.text,
        "live_anchors": live_anchors,
        "stale_anchors": stale_json,
        "actions": actions,
    })
}

/// The sweep report; the only place its top-level keys are written.
#[must_use]
fn sweep_report(
    projects_checked: Vec<Value>,
    counts: &SweepCounts,
    stale: Vec<Value>,
    how: &str,
) -> Value {
    json!({
        "projects_checked": projects_checked,
        "counts": counts.to_json(),
        "stale": stale,
        "changed": false,
        "how": how,
    })
}

/// Cross-check live public `memory_anchors` (`project` + `global`, zero `personal` leaks)
/// against one repository tree and its Code Graph (`footnote-code`) (#86). Read-only: never deletes or mutates memories.
pub fn sweep_stale_anchors(
    c: &Connection,
    project: &str,
    ctx: &RepoAnchorContext,
) -> Result<Value> {
    let norm = normalize_scope(project);
    anyhow::ensure!(
        !norm.is_empty() && norm != "personal",
        "cannot sweep stale anchors for scope {project:?}"
    );
    sweep_stale_anchors_multi(c, &[(norm.as_str(), ctx)])
}

/// Cross-check live public `memory_anchors` across one or more registered projects and `global`
/// scope (strictly excluding `personal` and foreign projects) (#86). Read-only: never deletes or mutates memories.
pub fn sweep_stale_anchors_multi(
    c: &Connection,
    projects: &[(&str, &RepoAnchorContext)],
) -> Result<Value> {
    let normalized = normalize_sweep_projects(projects);
    let projects_checked = projects_checked_json(&normalized);
    if normalized.is_empty() {
        let counts = SweepCounts::default();
        return Ok(sweep_report(
            projects_checked,
            &counts,
            Vec::new(),
            SWEEP_HOW_NO_PROJECTS,
        ));
    }

    let SweepInput { rows, tags } = load_sweep_input(c, &normalized)?;
    let all_targets: Vec<&RepoAnchorContext> = normalized.iter().map(|(_, ctx)| *ctx).collect();
    let ctx_by_project: HashMap<&str, &RepoAnchorContext> = normalized
        .iter()
        .map(|(n, ctx)| (n.as_str(), *ctx))
        .collect();

    let mut counts = SweepCounts::default();
    let mut stale_entries = Vec::new();
    for row in rows {
        let targets = targets_for_scope(&row.scope, &all_targets, &ctx_by_project);
        if targets.is_empty() {
            continue;
        }
        counts.checked_memories += 1;
        let checked = check_row_anchors(&row.anchors, targets, &mut counts);
        if checked.stale.is_empty() {
            continue;
        }
        let row_tags = tags.get(&row.id).map(Vec::as_slice).unwrap_or_default();
        let entry = build_stale_entry(row, row_tags, checked, targets, &mut counts);
        stale_entries.push(entry);
    }
    counts.stale_memories = stale_entries.len();
    Ok(sweep_report(
        projects_checked,
        &counts,
        stale_entries,
        SWEEP_HOW_REMEDIATE,
    ))
}

/// Safely replace one code anchor on a live public memory with a new anchor (#86).
/// Records history in `memory_anchor_history` so `undo_reanchor` (or swapping `from`/`to`) reverses it cleanly.
/// Never touches `personal` memories.
pub fn reanchor(c: &mut Connection, id: i64, from: &str, to: &str) -> Result<Value> {
    let from = anchor(from).context("`--from` must be a valid anchor of 1 to 300 characters")?;
    let to = anchor(to).context("`--to` must be a valid anchor of 1 to 300 characters")?;
    anyhow::ensure!(
        from != to,
        "`--from` and `--to` are the same anchor ({from})"
    );

    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (source, _) = live_memory_source(&tx, id, true)?;
    tx.execute_batch(ANCHORS)?;
    tx.execute_batch(ANCHOR_HISTORY)?;

    let had_from: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_anchors WHERE source_id=?1 AND anchor=?2)",
        params![source, &from],
        |r| r.get(0),
    )?;
    anyhow::ensure!(had_from, "memory {id} does not have anchor {from:?}");

    let had_new: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_anchors WHERE source_id=?1 AND anchor=?2)",
        params![source, &to],
        |r| r.get(0),
    )?;
    tx.execute(
        "DELETE FROM memory_anchors WHERE source_id=?1 AND anchor=?2",
        params![source, &from],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO memory_anchors(source_id, anchor) VALUES(?1, ?2)",
        params![source, &to],
    )?;
    tx.execute(
        "INSERT INTO memory_anchor_history(source_id, old_anchor, new_anchor, had_new, changed_at)
         VALUES(?1, ?2, ?3, ?4, date('now'))",
        params![source, &from, &to, i64::from(had_new)],
    )?;
    tx.execute(
        "UPDATE sources SET revision=revision+1 WHERE id=?1",
        [source],
    )?;
    tx.commit()?;

    let anchors = anchors_for_ids(c, &[id])?.remove(&id).unwrap_or_default();
    Ok(json!({
        "action": "reanchor",
        "id": id,
        "from": from,
        "to": to,
        "anchors": anchors,
        "reversible_by": format!("footnote memory-clean --undo-reanchor {id}"),
    }))
}

/// Undo the most recent `reanchor` on a live public memory, restoring its exact previous anchor set (#86).
/// Never touches `personal` memories.
pub fn undo_reanchor(c: &mut Connection, id: i64) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (source, _) = live_memory_source(&tx, id, true)?;
    if !has_table(&tx, "memory_anchor_history")? {
        bail!("memory {id} has no re-anchor change to undo");
    }
    let last: Option<(i64, String, String, i64)> = tx
        .query_row(
            "SELECT id, old_anchor, new_anchor, had_new
             FROM memory_anchor_history
             WHERE source_id=?1
             ORDER BY id DESC LIMIT 1",
            [source],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((hist_id, old_anchor, new_anchor, had_new)) = last else {
        bail!("memory {id} has no re-anchor change to undo");
    };
    tx.execute_batch(ANCHORS)?;
    if had_new == 0 {
        tx.execute(
            "DELETE FROM memory_anchors WHERE source_id=?1 AND anchor=?2",
            params![source, &new_anchor],
        )?;
    }
    tx.execute(
        "INSERT OR IGNORE INTO memory_anchors(source_id, anchor) VALUES(?1, ?2)",
        params![source, &old_anchor],
    )?;
    tx.execute("DELETE FROM memory_anchor_history WHERE id=?1", [hist_id])?;
    tx.execute(
        "UPDATE sources SET revision=revision+1 WHERE id=?1",
        [source],
    )?;
    tx.commit()?;

    let anchors = anchors_for_ids(c, &[id])?.remove(&id).unwrap_or_default();
    Ok(json!({
        "action": "undo_reanchor",
        "id": id,
        "restored_anchor": old_anchor,
        "removed_anchor": if had_new == 0 { json!(new_anchor) } else { Value::Null },
        "anchors": anchors,
    }))
}

/// Safely replace a live public memory with updated text (and optional explicit code anchors),
/// inheriting its kind, scope, and tags and marking the old memory `superseded` (#86).
/// Reversible via `restore(c, old_id)`. Never touches `personal` memories.
pub fn supersede_memory(
    c: &mut Connection,
    old_id: i64,
    new_text: &str,
    new_anchors: Option<&[String]>,
    models: &[PathBuf],
) -> Result<Value> {
    let trimmed = new_text.trim();
    anyhow::ensure!(
        !trimmed.is_empty() && trimmed.chars().count() <= MAX_TEXT,
        "replacement text must be 1 to {MAX_TEXT} characters"
    );
    // The checks, the reads and the save run in one transaction, so the memory cannot change between them.
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (source, _) = live_memory_source(&tx, old_id, true)?;
    let (kind, scope, old_text): (String, String, String) = tx.query_row(
        &format!(
            "SELECT m.kind, {MEMORY_SCOPE}, ch.text
             FROM memories m JOIN chunks ch ON ch.source_id=m.source_id
             WHERE m.source_id=?1 AND ch.id=?2"
        ),
        params![source, old_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let tags = tags_of(&tx, old_id)?;
    let today = crate::dates::current_utc_date();
    anyhow::ensure!(
        trimmed != old_text.trim(),
        "replacement text is identical to memory {old_id}; use `--reanchor` to update anchors without changing text"
    );
    let mut item = json!({
        "text": trimmed,
        "kind": kind,
        "scope": scope,
        "observed_at": today,
        "tags": tags,
        "supersedes": old_id,
    });
    if let Some(code) = new_anchors {
        item["code"] = json!(code);
    }
    // The replacement goes through the same checks and write as any `remember` item.
    ensure_memory_db(&tx)?;
    ensure_write_tables(&tx)?;
    let mut batch = SaveBatch::new(&tx, "cli");
    let parsed = parse_remember_item(&tx, &item, "cli", None)?;
    batch.save(&tx, parsed)?;
    tx.commit()?;
    let report = post_commit_enrich(c, batch, models);
    let created = report["stored"]
        .as_array()
        .and_then(|arr| arr.first())
        .context("replacement memory already exists as a live duplicate; nothing superseded")?;
    Ok(json!({
        "action": "supersede",
        "superseded": old_id,
        "created": created["id"],
        "scope": created["scope"],
        "kind": created["kind"],
        "tags": created["tags"],
        "code": created.get("code").cloned().unwrap_or_else(|| json!([])),
        "reversible_by": format!("footnote memory-restore {old_id}"),
    }))
}

/// Safely soft-archive a live public memory (`status='deleted'`, never physically deleted) (#86).
/// Reversible via `restore(c, id)`. Never touches `personal` memories.
pub fn archive_memory(c: &mut Connection, id: i64) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (source, _) = live_memory_source(&tx, id, true)?;
    let (kind, scope): (String, String) = tx.query_row(
        &format!("SELECT kind, {MEMORY_SCOPE} FROM memories m WHERE source_id=?1"),
        [source],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    retire(&tx, source, "deleted")?;
    tx.commit()?;
    let _ = lexical::sync(c);
    Ok(json!({
        "action": "archive",
        "archived": id,
        "kind": kind,
        "scope": scope,
        "reversible_by": format!("footnote memory-restore {id}"),
    }))
}

#[cfg(test)]
mod tests;
