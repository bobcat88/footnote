// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! The impact radius of an edit before it lands (#417): which definitions the edited lines sit in, how far a change to
//! each one spreads through its callers, whether a test reaches it, and a low / medium / high level from one rule.
//! The `PreToolUse` hook and `footnote code impact` both render [`SymbolImpact::line`], so the two always agree.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

/// How many caller levels an impact summary walks.
pub const EDIT_IMPACT_DEPTH: usize = 3;
/// `walk_impact_callers` stops after the level where it reached `4 * limit` callers: 200 callers here.
const WALK_LIMIT: usize = 50;
const WALK_CAP: usize = WALK_LIMIT * 4;
/// Definitions summarized per edit: a whole-file rewrite touches every definition, and each one costs a walk.
// shortcut: the first 8 edited definitions in file order are summarized, the rest only counted in `more`; raise if
// whole-file rewrites need a full ranking.
pub const EDIT_IMPACT_MAX_SYMBOLS: usize = 8;

/// A changed line range on the old side of an edit (1-based). `count == 0` marks a pure insertion after line `start`,
/// as in a unified diff's `@@ -start,0` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LineRange {
    pub start: i64,
    pub count: i64,
}

/// How far an edit's effect reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Radius {
    Low,
    Medium,
    High,
}

impl Radius {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    #[must_use]
    fn raised(self) -> Self {
        match self {
            Self::Low => Self::Medium,
            Self::Medium | Self::High => Self::High,
        }
    }
}

/// Production callers (callers that are not tests): how far a change spreads. Tests are coverage, not spread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Spread {
    pub callers: usize,
    pub files: usize,
    /// Deepest level of a production caller (0 without one).
    pub depth: usize,
}

/// What an impact summary counts, and what the radius rule reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImpactCounts {
    /// Distinct transitive callers up to [`EDIT_IMPACT_DEPTH`] levels, tests included.
    pub callers: usize,
    /// Distinct files those callers sit in.
    pub files: usize,
    /// Deepest caller level reached (0 without callers).
    pub depth: usize,
    /// Callers that are tests.
    pub tests: usize,
    /// The definition is public or exported.
    pub public: bool,
    /// The same counts over production callers only.
    pub spread: Spread,
    /// True when at least one caller sits in a file other than the edited definition's file.
    pub has_external_caller: bool,
}

impl ImpactCounts {
    /// The radius rule (#417), over production callers (`spread`):
    ///
    /// 1. **high** with 20 or more production callers, or production callers in 8 or more files;
    /// 2. otherwise **medium** with 5 or more, or in 3 or more files, or a production caller 3 levels up;
    /// 3. otherwise **low**.
    ///
    /// Then one level up (never past high) when there is a production caller and either no test reaches the
    /// definition, or it is public and its production callers span 2 or more files. A definition only tests call
    /// stays low. A walk cut at 200 callers is high (see [`SymbolImpact::radius`]).
    #[must_use]
    pub fn radius(&self) -> Radius {
        let s = self.spread;
        let base = if s.callers >= 20 || s.files >= 8 {
            Radius::High
        } else if s.callers >= 5 || s.files >= 3 || s.depth >= 3 {
            Radius::Medium
        } else {
            Radius::Low
        };
        let raise = s.callers > 0 && (self.tests == 0 || (self.public && s.files >= 2));
        if raise { base.raised() } else { base }
    }
}

/// The impact summary of one edited definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolImpact {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub lines: [i64; 2],
    pub counts: ImpactCounts,
    /// The walk stopped at 200 callers: `counts.callers` is a lower bound.
    pub capped: bool,
    /// The definition is itself a test.
    pub is_test: bool,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl SymbolImpact {
    /// [`ImpactCounts::radius`], or high when the walk stopped at 200 callers.
    #[must_use]
    pub fn radius(&self) -> Radius {
        if self.capped {
            Radius::High
        } else {
            self.counts.radius()
        }
    }

    /// One line, the same in the hook and in `footnote code impact`:
    /// `Impact of editing parse_args (src/cli.rs): 14 callers in 6 files, depth 3, 3 tests reach it, public: radius high`.
    #[must_use]
    pub fn line(&self) -> String {
        let c = &self.counts;
        let mut parts = Vec::with_capacity(4);
        if c.callers == 0 {
            parts.push("no callers".to_string());
        } else {
            let more = if self.capped { "+" } else { "" };
            parts.push(format!(
                "{}{more} {} in {}, depth {}",
                c.callers,
                if c.callers == 1 { "caller" } else { "callers" },
                plural(c.files, "file", "files"),
                c.depth
            ));
        }
        parts.push(if self.is_test {
            "is a test".to_string()
        } else {
            match c.tests {
                0 => "no tests reach it".to_string(),
                1 => "1 test reaches it".to_string(),
                n => format!("{n} tests reach it"),
            }
        });
        if c.public {
            parts.push("public".to_string());
        }
        format!(
            "Impact of editing {} ({}): {}: radius {}",
            self.name,
            self.path,
            parts.join(", "),
            self.radius().as_str()
        )
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "symbol": self.name,
            "kind": self.kind,
            "path": self.path,
            "lines": self.lines,
            "callers": self.counts.callers,
            "capped": self.capped,
            "files": self.counts.files,
            "depth": self.counts.depth,
            "tests": self.counts.tests,
            "is_test": self.is_test,
            "public": self.counts.public,
            "radius": self.radius().as_str(),
            "line": self.line(),
        })
    }
}

/// One edited file: its graph-relative path, the changed line ranges, and its current text when the caller has it
/// (used to skip a file changed since indexing, and to read a definition's first line for its visibility).
#[derive(Debug, Clone, Copy)]
pub struct EditSite<'a> {
    pub path: &'a str,
    pub ranges: &'a [LineRange],
    pub current: Option<&'a str>,
}

/// The summaries of an edit, highest radius first.
/// A direct (depth-1) caller of an edited definition, collected during [`edit_impact_in`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DirectCaller {
    pub path: String,
    pub name: String,
    pub is_test: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditImpact {
    pub symbols: Vec<SymbolImpact>,
    /// Edited definitions past [`EDIT_IMPACT_MAX_SYMBOLS`], not summarized.
    pub more: usize,
    /// Edited paths that gave no definition: not in the graph, changed since indexing, or no definition on those lines.
    pub unmapped: Vec<String>,
    /// Unique direct (depth-1) callers across all summarized definitions, non-test callers first.
    pub direct_callers: Vec<DirectCaller>,
}

struct Def {
    id: i64,
    file_id: i64,
    name: String,
    kind: String,
    signature: String,
    scip: String,
    path: String,
    line: i64,
    end_line: i64,
}

/// Whether a definition is public or exported, from its signature or its first source line. Rust: `pub` (a restricted
/// `pub(crate)` stays inside the crate); TypeScript and JavaScript: `export`; Python: no leading `_`; Go: a capital
/// letter; Java, Kotlin and C#: `public`. Other languages: not public.
#[must_use]
pub fn is_public(path: &str, name: &str, signature: &str, source_line: Option<&str>) -> bool {
    let texts = || {
        std::iter::once(signature)
            .chain(source_line)
            .map(str::trim_start)
    };
    match path.rsplit('.').next().unwrap_or("") {
        "rs" => texts().any(|t| t.starts_with("pub ")),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => {
            texts().any(|t| t.starts_with("export "))
        }
        "py" | "pyi" => !name.starts_with('_'),
        "go" => name.chars().next().is_some_and(char::is_uppercase),
        "java" | "kt" | "cs" => texts().any(|t| t.contains("public ")),
        _ => false,
    }
}

fn source_line(text: &str, line: i64) -> Option<&str> {
    usize::try_from(line.checked_sub(1)?)
        .ok()
        .and_then(|i| text.lines().nth(i))
}

fn in_rust_test_module(c: &Connection, def: &Def) -> Result<bool> {
    if !def.path.ends_with(".rs") {
        return Ok(false);
    }
    let mut q = c.prepare_cached(
        "SELECT name, line, end_line FROM symbols WHERE file_id = ?1 AND kind = 'module'",
    )?;
    let rows = q.query_map([def.file_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, Option<i64>>(2)?,
        ))
    })?;
    for row in rows {
        if let (name, Some(start), Some(end)) = row?
            && super::is_test_mod_segment(&name)
            && start <= def.line
            && def.line <= end
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn summarize(
    c: &Connection,
    def: &Def,
    source: Option<&str>,
) -> Result<(SymbolImpact, Vec<DirectCaller>)> {
    let (callers, _) = super::walk_impact_callers(c, &[def.id], EDIT_IMPACT_DEPTH, WALK_LIMIT)?;
    let capped = callers.len() >= WALK_CAP;
    let mut distinct: HashSet<(&str, &str, i64)> = HashSet::new();
    let mut direct_seen: HashSet<(&str, &str)> = HashSet::new();
    let mut direct_callers: Vec<DirectCaller> = Vec::new();
    let (mut files, mut prod_files): (BTreeSet<&str>, BTreeSet<&str>) = Default::default();
    let (mut tests, mut depth) = (0usize, 0usize);
    let mut spread = Spread::default();
    for caller in &callers {
        if caller.level == 1 && direct_seen.insert((caller.path.as_str(), caller.name.as_str())) {
            direct_callers.push(DirectCaller {
                path: caller.path.clone(),
                name: caller.name.clone(),
                is_test: caller.is_test,
            });
        }
        if distinct.insert((caller.path.as_str(), caller.name.as_str(), caller.line)) {
            files.insert(caller.path.as_str());
            depth = depth.max(caller.level);
            if caller.is_test {
                tests += 1;
            } else {
                spread.callers += 1;
                spread.depth = spread.depth.max(caller.level);
                prod_files.insert(caller.path.as_str());
            }
        }
    }
    spread.files = prod_files.len();
    let line = source.and_then(|s| source_line(s, def.line));
    let is_test = super::is_test_caller(&def.path, &def.name, &def.kind, Some(&def.scip))
        || in_rust_test_module(c, def)?;
    let has_external_caller = files.iter().any(|&p| p != def.path.as_str());
    Ok((
        SymbolImpact {
            name: def.name.clone(),
            kind: def.kind.clone(),
            path: def.path.clone(),
            lines: [def.line, def.end_line],
            counts: ImpactCounts {
                callers: distinct.len(),
                files: files.len(),
                depth,
                tests,
                public: is_public(&def.path, &def.name, &def.signature, line),
                spread,
                has_external_caller,
            },
            capped,
            is_test,
        },
        direct_callers,
    ))
}

fn by_radius(a: &SymbolImpact, b: &SymbolImpact) -> std::cmp::Ordering {
    b.radius()
        .cmp(&a.radius())
        .then(b.counts.callers.cmp(&a.counts.callers))
        .then(a.path.cmp(&b.path))
        .then(a.lines.cmp(&b.lines))
        .then(a.name.cmp(&b.name))
}

/// The impact of an edit to `sites`: the definitions its changed lines sit in (the tightest one when definitions nest,
/// as in `impact --diff`), each summarized with its callers up to [`EDIT_IMPACT_DEPTH`] levels. A site whose current
/// text no longer matches the indexed file is reported in `unmapped`, since its line numbers cannot be trusted.
pub fn edit_impact(db: &Path, sites: &[EditSite<'_>]) -> Result<EditImpact> {
    let c = crate::open_reader(db)?;
    edit_impact_in(&c, sites)
}

/// [`edit_impact`] on an already-open read-only code-graph connection so callers can query both
/// definition impact and file dependents without reopening SQLite.
pub fn edit_impact_in(c: &Connection, sites: &[EditSite<'_>]) -> Result<EditImpact> {
    let mut file_q = c.prepare_cached("SELECT id, sha256 FROM files WHERE path = ?1")?;
    let mut sym_q = c.prepare_cached(
        "SELECT id, name, kind, signature, scip, line, end_line FROM symbols
         WHERE file_id = ?1 AND kind != 'module' AND line IS NOT NULL AND end_line IS NOT NULL
         ORDER BY line, end_line, name, id",
    )?;
    let mut out = EditImpact::default();
    let mut picked: Vec<(Def, Option<&str>)> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    for site in sites {
        let path = site.path.replace('\\', "/");
        let row: Option<(i64, String)> = file_q
            .query_row([&path], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((file_id, sha)) = row else {
            out.unmapped.push(path);
            continue;
        };
        if site
            .current
            .is_some_and(|text| sha.len() == 64 && footnote_core::hash(text.as_bytes()) != sha)
        {
            out.unmapped.push(path);
            continue;
        }
        let defs: Vec<Def> = sym_q
            .query_map([file_id], |r| {
                Ok(Def {
                    id: r.get(0)?,
                    file_id,
                    name: r.get(1)?,
                    kind: r.get(2)?,
                    signature: r.get(3)?,
                    scip: r.get(4)?,
                    path: path.clone(),
                    line: r.get(5)?,
                    end_line: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let spans: Vec<(i64, i64)> = defs.iter().map(|d| (d.line, d.end_line)).collect();
        let mut hit: BTreeSet<usize> = BTreeSet::new();
        for r in &merge_ranges(site.ranges) {
            hit.extend(super::hunk_symbol_indexes(&spans, r.start, r.count));
        }
        if hit.is_empty() {
            out.unmapped.push(path);
            continue;
        }
        let mut defs: Vec<Option<Def>> = defs.into_iter().map(Some).collect();
        for i in hit {
            if let Some(def) = defs[i].take()
                && seen.insert(def.id)
            {
                if picked.len() < EDIT_IMPACT_MAX_SYMBOLS {
                    picked.push((def, site.current));
                } else {
                    out.more += 1;
                }
            }
        }
    }
    let mut seen_direct: HashSet<(String, String)> = HashSet::new();
    for (def, source) in &picked {
        let (sym, callers) = summarize(c, def, *source)?;
        out.symbols.push(sym);
        for caller in callers {
            if seen_direct.insert((caller.path.clone(), caller.name.clone())) {
                out.direct_callers.push(caller);
            }
        }
    }
    out.direct_callers
        .sort_by(|a, b| (a.is_test, &a.path, &a.name).cmp(&(b.is_test, &b.path, &b.name)));
    out.symbols.sort_by(by_radius);
    Ok(out)
}

/// The impact summary of every definition named `name` (at most 10, as `impact` finds them), for `footnote code impact`.
/// `root` is the project folder, read for a definition's first line when the signature does not show its visibility.
pub fn symbol_impacts(db: &Path, root: Option<&Path>, name: &str) -> Result<Vec<SymbolImpact>> {
    let c = crate::open_reader(db)?;
    let guard = root.map(crate::read::GuardCtx::new);
    symbol_impacts_in(&c, guard.as_ref(), name)
}

/// [`symbol_impacts`] reusing an open graph reader and optional [`crate::read::GuardCtx`].
pub fn symbol_impacts_in(
    c: &Connection,
    guard: Option<&crate::read::GuardCtx<'_>>,
    name: &str,
) -> Result<Vec<SymbolImpact>> {
    let defs: Vec<Def> = c
        .prepare(
            "SELECT s.id, s.file_id, s.name, s.kind, s.signature, s.scip, f.path, s.line, s.end_line
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND s.kind != 'module' AND s.line IS NOT NULL AND s.end_line IS NOT NULL
             ORDER BY f.path, s.line LIMIT 10",
        )?
        .query_map([name], |r| {
            Ok(Def {
                id: r.get(0)?,
                file_id: r.get(1)?,
                name: r.get(2)?,
                kind: r.get(3)?,
                signature: r.get(4)?,
                scip: r.get(5)?,
                path: r.get::<_, String>(6)?.replace('\\', "/"),
                line: r.get(7)?,
                end_line: r.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut sources: HashMap<String, Option<String>> = HashMap::new();
    let mut out = Vec::with_capacity(defs.len());
    for def in &defs {
        let source = sources
            .entry(def.path.clone())
            .or_insert_with(|| guard.and_then(|g| g.read(&def.path).ok().map(|f| f.text)));
        out.push(summarize(c, def, source.as_deref())?.0);
    }
    out.sort_by(by_radius);
    Ok(out)
}

/// A project file's text for an impact summary, through the guarded reader: regular files only (a FIFO or device would
/// block), no symlinks or ignored paths, at most `MAX_SOURCE_FILE_BYTES` read, UTF-8 text. `None` otherwise.
#[must_use]
pub fn read_source(root: &Path, rel_path: &str) -> Option<String> {
    crate::read::safe_read_source(root, rel_path)
        .ok()
        .map(|g| g.text)
}

fn split_lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

/// Most edit steps the line diff explores before it gives up and marks the whole differing middle as changed: its
/// trace holds about `MAX_DIFF_STEPS²` integers (256 KiB here) and its time is `O((n + m) · MAX_DIFF_STEPS)`.
const MAX_DIFF_STEPS: usize = 256;

/// A minimal line diff of `a` against `b` (Myers, O((n + m) · d)): which lines of `a` are deleted, and before which
/// index of `a` new lines are inserted. `None` when more than `MAX_DIFF_STEPS` edits are needed.
fn myers(a: &[&str], b: &[&str]) -> Option<(Vec<bool>, Vec<usize>)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max_d = (a.len() + b.len()).min(MAX_DIFF_STEPS) as isize;
    let off = max_d + 1;
    let mut v = vec![0isize; (2 * off + 1) as usize];
    // `trace[d]` keeps `v[k]` for `k` in `-(d + 1)..=d + 1` as it was before step `d`.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut end = None;
    'search: for d in 0..=max_d {
        trace.push(v[(off - d - 1) as usize..=(off + d + 1) as usize].to_vec());
        for k in (-d..=d).step_by(2) {
            let idx = (off + k) as usize;
            let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                end = Some(d);
                break 'search;
            }
        }
    }
    end?;
    let mut deleted = vec![false; a.len()];
    let mut inserts = Vec::new();
    let (mut x, mut y) = (n, m);
    for (d, snap) in trace.iter().enumerate().rev() {
        let d = d as isize;
        let at = |k: isize| snap[(k + d + 1) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && at(k - 1) < at(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = at(prev_k);
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                inserts.push(x as usize);
            } else {
                deleted[prev_x as usize] = true;
            }
        }
        x = prev_x;
        y = prev_y;
    }
    Some((deleted, inserts))
}

/// The old-side line ranges that turning `old` into `new` changes, 1-based within `old`: common leading and trailing
/// lines are dropped, then a minimal line diff of the middle marks the old lines that go and where new lines come in.
/// A middle that needs more than `MAX_DIFF_STEPS` edits is marked changed as a whole.
#[must_use]
pub fn changed_ranges(old: &str, new: &str) -> Vec<LineRange> {
    let (old, new) = (split_lines(old), split_lines(new));
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    let o = &old[prefix..old.len() - suffix];
    let n = &new[prefix..new.len() - suffix];
    let (changed, inserts) = myers(o, n).unwrap_or_else(|| {
        let inserts = if o.is_empty() && !n.is_empty() {
            vec![0]
        } else {
            vec![]
        };
        (vec![true; o.len()], inserts)
    });
    let mut out = Vec::new();
    let mut j = 0usize;
    while j < o.len() {
        if changed[j] {
            let start = j;
            while j < o.len() && changed[j] {
                j += 1;
            }
            out.push(LineRange {
                start: (prefix + start + 1) as i64,
                count: (j - start) as i64,
            });
        } else {
            j += 1;
        }
    }
    for at in inserts {
        let touches_change =
            (at > 0 && changed[at - 1]) || changed.get(at).copied().unwrap_or(false);
        if !touches_change {
            out.push(LineRange {
                start: (prefix + at) as i64,
                count: 0,
            });
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The 1-based line of a byte offset, counting only the newlines since the previous call (#417): matches come in file
/// order, so a `replace_all` over a large file stays linear. A position before the last one counts from the start.
struct LineCursor {
    byte: usize,
    line: i64,
}

impl LineCursor {
    fn line_at(&mut self, text: &str, byte: usize) -> i64 {
        if byte < self.byte {
            (self.byte, self.line) = (0, 1);
        }
        self.line += text.as_bytes()[self.byte..byte]
            .iter()
            .filter(|&&b| b == b'\n')
            .count() as i64;
        self.byte = byte;
        self.line
    }
}

/// Sorted ranges with overlapping or touching changed spans merged, and insertions inside a changed span dropped, so
/// a `replace_all` with thousands of matches maps to definitions in a few passes.
fn merge_ranges(ranges: &[LineRange]) -> Vec<LineRange> {
    let mut sorted = ranges.to_vec();
    sorted.sort();
    let mut spans: Vec<LineRange> = Vec::new();
    for r in sorted.iter().filter(|r| r.count > 0) {
        match spans.last_mut() {
            Some(last) if r.start <= last.start + last.count => {
                last.count = last.count.max(r.start + r.count - last.start);
            }
            _ => spans.push(*r),
        }
    }
    let mut out = spans.clone();
    for r in sorted.iter().filter(|r| r.count == 0) {
        // An insertion after line `start` sits inside a span holding both `start` and `start + 1`.
        let inside = spans
            .iter()
            .any(|s| s.start <= r.start && r.start + 1 < s.start + s.count);
        if !inside {
            out.push(*r);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Where the text an edit replaces sits in `current`, as old-side line ranges. Each `(old, new)` chunk is searched from
/// the end of the previous match, then from the start (a multi-edit's later chunk may come first in the file); with `all`
/// every occurrence counts. Only the lines that `old` → `new` changes are kept when `new` is given, so context lines an
/// agent adds for uniqueness do not spill the range into a neighbouring definition. A chunk not found adds nothing.
#[must_use]
pub fn replacement_ranges(
    current: &str,
    chunks: &[(&str, Option<&str>)],
    all: bool,
) -> Vec<LineRange> {
    let crlf = current.contains("\r\n");
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut lines = LineCursor { byte: 0, line: 1 };
    for &(old, new) in chunks {
        if old.is_empty() {
            continue;
        }
        let converted;
        let needle = if crlf && !old.contains("\r\n") && !current.contains(old) {
            converted = old.replace('\n', "\r\n");
            converted.as_str()
        } else {
            old
        };
        let local = new.map(|n| changed_ranges(old, n));
        let mut from = if all { 0 } else { cursor };
        let mut found_any = false;
        loop {
            let hit = current
                .get(from..)
                .and_then(|rest| rest.find(needle))
                .map(|p| from + p)
                .or_else(|| {
                    (!found_any && from > 0)
                        .then(|| current.find(needle))
                        .flatten()
                });
            let Some(at) = hit else { break };
            found_any = true;
            let first = lines.line_at(current, at);
            match &local {
                Some(ranges) => out.extend(ranges.iter().map(|r| LineRange {
                    start: first + r.start - 1,
                    count: r.count,
                })),
                None => out.push(LineRange {
                    start: first,
                    count: old.lines().count().max(1) as i64,
                }),
            }
            from = at + needle.len();
            cursor = from;
            if !all {
                break;
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule over production `(callers, files, depth)`, `tests` reaching it and visibility.
    fn rate(prod: (usize, usize, usize), tests: usize, public: bool) -> Radius {
        let (callers, files, depth) = prod;
        ImpactCounts {
            callers: callers + tests,
            files: files + usize::from(tests > 0),
            depth,
            tests,
            public,
            spread: Spread {
                callers,
                files,
                depth,
            },
            has_external_caller: false,
        }
        .radius()
    }

    #[test]
    fn radius_rule_levels_and_raises() {
        // No callers: low, whatever the visibility.
        assert_eq!(rate((0, 0, 0), 0, false), Radius::Low);
        assert_eq!(rate((0, 0, 0), 0, true), Radius::Low);
        // Only tests call it: low, even when many tests and public.
        assert_eq!(rate((0, 0, 0), 30, true), Radius::Low);
        // Few production callers, one file, tested, private: low.
        assert_eq!(rate((2, 1, 1), 1, false), Radius::Low);
        // Few callers but no test reaches them: raised to medium.
        assert_eq!(rate((2, 1, 1), 0, false), Radius::Medium);
        // Public with production callers in two files: raised to medium.
        assert_eq!(rate((3, 2, 1), 1, true), Radius::Medium);
        assert_eq!(rate((3, 2, 1), 1, false), Radius::Low);
        // Medium by callers, files or depth.
        assert_eq!(rate((5, 1, 1), 1, false), Radius::Medium);
        assert_eq!(rate((3, 3, 1), 1, false), Radius::Medium);
        assert_eq!(rate((3, 1, 3), 1, false), Radius::Medium);
        // Medium raised to high: the issue's example (14 callers in 6 files, 3 of them tests).
        assert_eq!(rate((11, 5, 3), 3, true), Radius::High);
        assert_eq!(rate((11, 5, 3), 0, false), Radius::High);
        assert_eq!(rate((11, 5, 3), 3, false), Radius::Medium);
        // High by callers or files, never past high.
        assert_eq!(rate((20, 1, 1), 1, false), Radius::High);
        assert_eq!(rate((4, 8, 1), 0, true), Radius::High);
    }

    #[test]
    fn line_is_compact_and_matches_the_issue_example() {
        let s = SymbolImpact {
            name: "parse_args".into(),
            kind: "function".into(),
            path: "src/cli.rs".into(),
            lines: [10, 40],
            counts: ImpactCounts {
                callers: 14,
                files: 6,
                depth: 3,
                tests: 3,
                public: true,
                spread: Spread {
                    callers: 11,
                    files: 5,
                    depth: 3,
                },
                has_external_caller: true,
            },
            capped: false,
            is_test: false,
        };
        assert_eq!(
            s.line(),
            "Impact of editing parse_args (src/cli.rs): 14 callers in 6 files, depth 3, 3 tests reach it, public: radius high"
        );
        let lonely = SymbolImpact {
            name: "lonely".into(),
            counts: ImpactCounts::default(),
            ..s.clone()
        };
        assert_eq!(
            lonely.line(),
            "Impact of editing lonely (src/cli.rs): no callers, no tests reach it: radius low"
        );
        let capped = SymbolImpact {
            counts: ImpactCounts {
                callers: 200,
                files: 1,
                depth: 1,
                tests: 1,
                public: false,
                spread: Spread::default(),
                has_external_caller: false,
            },
            capped: true,
            ..s
        };
        assert!(
            capped
                .line()
                .ends_with("200+ callers in 1 file, depth 1, 1 test reaches it: radius high"),
            "{}",
            capped.line()
        );
    }

    #[test]
    fn visibility_by_language() {
        assert!(is_public("a.rs", "f", "pub fn f()", None));
        assert!(!is_public("a.rs", "f", "pub(crate) fn f()", None));
        assert!(!is_public("a.rs", "f", "fn f()", None));
        assert!(is_public(
            "a.ts",
            "f",
            "function f() {",
            Some("export function f() {")
        ));
        assert!(!is_public(
            "a.ts",
            "f",
            "function f() {",
            Some("function f() {")
        ));
        assert!(is_public("a.py", "f", "def f():", None));
        assert!(!is_public("a.py", "_f", "def _f():", None));
        assert!(is_public("a.go", "Run", "func Run()", None));
        assert!(!is_public("a.go", "run", "func run()", None));
        assert!(is_public("A.java", "f", "public void f()", None));
        assert!(!is_public("a.md", "f", "pub f", None));
    }

    #[test]
    fn changed_ranges_marks_edits_deletions_and_insertions() {
        let old = "a\nb\nc\nd\ne\n";
        // One line changed.
        assert_eq!(
            changed_ranges(old, "a\nb\nX\nd\ne\n"),
            vec![LineRange { start: 3, count: 1 }]
        );
        // Two separate changes stay two ranges.
        assert_eq!(
            changed_ranges(old, "X\nb\nc\nd\nY\n"),
            vec![
                LineRange { start: 1, count: 1 },
                LineRange { start: 5, count: 1 }
            ]
        );
        // A pure insertion after line 2.
        assert_eq!(
            changed_ranges(old, "a\nb\nnew\nc\nd\ne\n"),
            vec![LineRange { start: 2, count: 0 }]
        );
        // A deletion of lines 2-3.
        assert_eq!(
            changed_ranges(old, "a\nd\ne\n"),
            vec![LineRange { start: 2, count: 2 }]
        );
        // An insertion far from a change keeps both.
        assert_eq!(
            changed_ranges(old, "a\nnew\nb\nc\nd\nE\n"),
            vec![
                LineRange { start: 1, count: 0 },
                LineRange { start: 5, count: 1 }
            ]
        );
        assert!(changed_ranges(old, old).is_empty());
    }

    #[test]
    fn replacement_ranges_skip_context_lines_and_follow_chunks() {
        let current = "fn a() {\n    1\n}\n\nfn b() {\n    2\n}\n";
        // Context line `}` and blank line around the changed body line are not part of the range.
        let r = replacement_ranges(
            current,
            &[("}\n\nfn b() {\n    2\n", Some("}\n\nfn b() {\n    3\n"))],
            false,
        );
        assert_eq!(r, vec![LineRange { start: 6, count: 1 }]);
        // Without new text, the whole old span counts.
        let r = replacement_ranges(current, &[("    1\n}", None)], false);
        assert_eq!(r, vec![LineRange { start: 2, count: 2 }]);
        // Not found: nothing.
        assert!(replacement_ranges(current, &[("zzz", Some("y"))], false).is_empty());
        // replace_all: every occurrence.
        let r = replacement_ranges("x\ny\nx\n", &[("x", Some("z"))], true);
        assert_eq!(
            r,
            vec![
                LineRange { start: 1, count: 1 },
                LineRange { start: 3, count: 1 }
            ]
        );
        // A later chunk earlier in the file is still found.
        let r = replacement_ranges(
            current,
            &[("    2", Some("    9")), ("    1", Some("    8"))],
            false,
        );
        assert_eq!(
            r,
            vec![
                LineRange { start: 2, count: 1 },
                LineRange { start: 6, count: 1 }
            ]
        );
        // CRLF files match LF old text.
        let crlf = "fn a() {\r\n    1\r\n}\r\n";
        let r = replacement_ranges(
            crlf,
            &[("fn a() {\n    1\n", Some("fn a() {\n    5\n"))],
            false,
        );
        assert_eq!(r, vec![LineRange { start: 2, count: 1 }]);
    }

    #[test]
    fn changed_ranges_do_not_jump_over_untouched_definitions() {
        // Review repro: a block added inside `a` and `d`'s body changed. Shared lines (`}`, blank) must not pull `b` and
        // `c` in, as the greedy pass did.
        let old = "fn a() {\n    x;\n}\n\nfn b() {\n    y;\n}\n\nfn c() {\n    w;\n}\n\nfn d() {\n    v;\n}\n";
        let new = old
            .replace("    x;\n", "    x;\n    if c {\n        z;\n    }\n")
            .replace("    v;\n", "    v2;\n");
        let ranges = changed_ranges(old, &new);
        assert_eq!(
            ranges,
            vec![
                LineRange { start: 2, count: 0 },
                LineRange {
                    start: 14,
                    count: 1
                }
            ]
        );
        // Mapped to `a` (1-3) and `d` (13-15) only.
        let spans = [(1, 3), (5, 7), (9, 11), (13, 15)];
        let hit: BTreeSet<usize> = merge_ranges(&ranges)
            .iter()
            .flat_map(|r| super::super::hunk_symbol_indexes(&spans, r.start, r.count))
            .collect();
        assert_eq!(hit.into_iter().collect::<Vec<_>>(), vec![0, 3]);
    }

    #[test]
    fn changed_ranges_fall_back_to_the_whole_middle_past_the_step_cap() {
        let old: String = (0..600).map(|i| format!("old {i}\n")).collect();
        let new: String = (0..600).map(|i| format!("new {i}\n")).collect();
        assert_eq!(
            changed_ranges(&old, &new),
            vec![LineRange {
                start: 1,
                count: 600
            }]
        );
    }

    #[test]
    fn large_replace_all_stays_linear_and_merges_ranges() {
        // Review repro: 40,000 one-letter matches in a 0.9 MB file took 13 s when each match counted lines from byte 0.
        let mut current = String::with_capacity(1 << 20);
        for i in 0..40_000 {
            current.push_str("q\n");
            current.push_str(&format!("    let value_{i:05} = compute();\n"));
        }
        assert!(current.len() > 900_000);
        let started = std::time::Instant::now();
        let ranges = replacement_ranges(&current, &[("q", Some("r"))], true);
        let merged = merge_ranges(&ranges);
        let took = started.elapsed();
        assert_eq!(ranges.len(), 40_000);
        assert_eq!(
            ranges[39_999],
            LineRange {
                start: 79_999,
                count: 1
            }
        );
        // Generous for an unoptimized test build; the quadratic count took seconds even in release.
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        assert_eq!(merged.len(), 40_000, "lines 1, 3, 5... do not touch");
        let touching = merge_ranges(&[
            LineRange { start: 1, count: 2 },
            LineRange { start: 3, count: 1 },
            LineRange { start: 2, count: 0 },
            LineRange { start: 9, count: 0 },
            LineRange { start: 2, count: 3 },
        ]);
        assert_eq!(
            touching,
            vec![
                LineRange { start: 1, count: 4 },
                LineRange { start: 9, count: 0 }
            ]
        );
    }

    #[test]
    fn read_source_reads_regular_files_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/dir.rs")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "fn a() {}\n").unwrap();
        assert_eq!(
            read_source(dir.path(), "src/lib.rs").as_deref(),
            Some("fn a() {}\n")
        );
        assert_eq!(read_source(dir.path(), "src/dir.rs"), None);
        assert_eq!(read_source(dir.path(), "src/missing.rs"), None);
        assert_eq!(read_source(dir.path(), "../outside.rs"), None);
    }

    fn fixture(dir: &Path, lib_sha: &str) -> std::path::PathBuf {
        let db = dir.join("code.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(super::super::SCHEMA).unwrap();
        c.execute(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/lib.rs', ?1), (2, 'src/api.rs', 'h2'),
                (3, 'tests/helper_test.rs', 'h3')",
            [lib_sha],
        )
        .unwrap();
        c.execute_batch(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's1', 'helper', 'function', 'pub fn helper() -> u32', 1, 3, 10),
                (2, 's2', 'lonely', 'function', 'fn lonely()', 1, 12, 15),
                (3, 's3', 'prod_a', 'function', 'pub fn prod_a()', 2, 1, 4),
                (4, 's4', 'prod_b', 'function', 'pub fn prod_b()', 2, 6, 9),
                (5, 's5', 'test_helper', 'function', 'fn test_helper()', 3, 1, 5);
             INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (1, 2, 2, 3, 'compiler'),
                (1, 2, 7, 4, 'compiler'),
                (1, 3, 3, 5, 'compiler');",
        )
        .unwrap();
        db
    }

    fn lib_text() -> String {
        let mut lines = vec!["// lib", "", "pub fn helper() -> u32 {"];
        lines.extend(["    let x = 1;"; 6]);
        lines.extend(["}", "", "fn lonely() {", "    let y = 2;", "    y;", "}"]);
        lines.join("\n") + "\n"
    }

    #[test]
    fn edit_inside_helper_reports_its_callers_files_and_tests() {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture(dir.path(), "h1");
        let text = lib_text();
        let ranges = replacement_ranges(
            &text,
            &[("    let x = 1;\n}", Some("    let x = 7;\n}"))],
            false,
        );
        assert_eq!(ranges, vec![LineRange { start: 9, count: 1 }]);
        let out = edit_impact(
            &db,
            &[EditSite {
                path: "src/lib.rs",
                ranges: &ranges,
                current: Some(&text),
            }],
        )
        .unwrap();
        assert_eq!(out.symbols.len(), 1, "{out:?}");
        let helper = &out.symbols[0];
        assert_eq!(helper.name, "helper");
        assert_eq!(
            helper.counts,
            ImpactCounts {
                callers: 3,
                files: 2,
                depth: 1,
                tests: 1,
                public: true,
                spread: Spread {
                    callers: 2,
                    files: 1,
                    depth: 1
                },
                has_external_caller: true,
            }
        );
        // Two production callers in one file and a test reaching it: low, public or not.
        assert_eq!(helper.radius(), Radius::Low);
        assert_eq!(
            helper.line(),
            "Impact of editing helper (src/lib.rs): 3 callers in 2 files, depth 1, 1 test reaches it, public: radius low"
        );
        // `footnote code impact helper` renders the same line.
        let by_name = symbol_impacts(&db, None, "helper").unwrap();
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].line(), helper.line());
        // Deterministic.
        let again = edit_impact(
            &db,
            &[EditSite {
                path: "src/lib.rs",
                ranges: &ranges,
                current: Some(&text),
            }],
        )
        .unwrap();
        assert_eq!(again, out);
    }

    /// A hub with more callers than the walk keeps is reported as capped (#509).
    #[test]
    fn edit_impact_marks_a_hub_past_the_walk_cap_as_capped() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("code.db");
        let mut c = Connection::open(&db).unwrap();
        c.execute_batch(super::super::SCHEMA).unwrap();
        let tx = c.transaction().unwrap();
        tx.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/lib.rs', 'h1'), (2, 'src/api.rs', 'h2');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's1', 'hub', 'function', 'pub fn hub()', 1, 1, 5);",
        )
        .unwrap();
        for i in 0..250_i64 {
            tx.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, ?2, ?3, 'function', 'fn', 2, ?4, ?4)",
                rusqlite::params![100 + i, format!("s{}", 100 + i), format!("c{i}"), 10 + i],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (1, 2, ?1, ?2, 'compiler')",
                rusqlite::params![10 + i, 100 + i],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        drop(c);
        let ranges = [LineRange { start: 2, count: 1 }];
        let out = edit_impact(
            &db,
            &[EditSite {
                path: "src/lib.rs",
                ranges: &ranges,
                current: None,
            }],
        )
        .unwrap();
        assert_eq!(out.symbols.len(), 1, "{out:?}");
        assert!(out.symbols[0].capped, "{out:?}");
        assert_eq!(out.symbols[0].counts.callers, WALK_CAP);
    }

    #[test]
    fn edit_without_callers_or_tests_says_so_and_unknown_or_stale_files_are_unmapped() {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture(dir.path(), "h1");
        let text = lib_text();
        let ranges = changed_ranges(&text, &text.replace("    let y = 2;", "    let y = 3;"));
        let out = edit_impact(
            &db,
            &[
                EditSite {
                    path: "src/lib.rs",
                    ranges: &ranges,
                    current: Some(&text),
                },
                EditSite {
                    path: "src/new.rs",
                    ranges: &ranges,
                    current: None,
                },
            ],
        )
        .unwrap();
        assert_eq!(out.symbols.len(), 1);
        assert_eq!(
            out.symbols[0].line(),
            "Impact of editing lonely (src/lib.rs): no callers, no tests reach it: radius low"
        );
        assert_eq!(out.unmapped, vec!["src/new.rs".to_string()]);

        // Lines between definitions map to none.
        let blank = [LineRange {
            start: 11,
            count: 1,
        }];
        let none = edit_impact(
            &db,
            &[EditSite {
                path: "src/lib.rs",
                ranges: &blank,
                current: None,
            }],
        )
        .unwrap();
        assert!(none.symbols.is_empty());
        assert_eq!(none.unmapped, vec!["src/lib.rs".to_string()]);

        // A file changed since indexing: its lines cannot be trusted.
        let dir2 = tempfile::tempdir().unwrap();
        let stale_db = fixture(dir2.path(), &footnote_core::hash(b"older text"));
        let stale = edit_impact(
            &stale_db,
            &[EditSite {
                path: "src/lib.rs",
                ranges: &ranges,
                current: Some(&text),
            }],
        )
        .unwrap();
        assert!(stale.symbols.is_empty());
        assert_eq!(stale.unmapped, vec!["src/lib.rs".to_string()]);
        // The same file, indexed at its current text: mapped.
        let dir3 = tempfile::tempdir().unwrap();
        let fresh_db = fixture(dir3.path(), &footnote_core::hash(text.as_bytes()));
        let fresh = edit_impact(
            &fresh_db,
            &[EditSite {
                path: "src/lib.rs",
                ranges: &ranges,
                current: Some(&text),
            }],
        )
        .unwrap();
        assert_eq!(fresh.symbols.len(), 1);
    }

    #[test]
    fn replacement_ranges_all_true_resets_cursor_across_chunks() {
        let current = "foo\nbar\nfoo\n";
        let ranges =
            replacement_ranges(current, &[("bar", Some("baz")), ("foo", Some("qux"))], true);
        let starts: Vec<i64> = ranges.iter().map(|r| r.start).collect();
        assert_eq!(starts, vec![1, 2, 3]);
    }
}
