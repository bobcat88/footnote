// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://github.com/bobcat88/footnote.

//! The impact radius of an edit before it lands (#417): which definitions the edited lines sit in, how far a change to
//! each one spreads through its callers, whether a test reaches it, and a low / medium / high level from one rule.
//! The `PreToolUse` hook and `footnote code impact` both render [`SymbolImpact::line`], so the two always agree.

use anyhow::{Context, Result};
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditImpact {
    pub symbols: Vec<SymbolImpact>,
    /// Edited definitions past [`EDIT_IMPACT_MAX_SYMBOLS`], not summarized.
    pub more: usize,
    /// Edited paths that gave no definition: not in the graph, changed since indexing, or no definition on those lines.
    pub unmapped: Vec<String>,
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

fn open(db: &Path) -> Result<Connection> {
    Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).with_context(|| {
        format!(
            "no code graph at {}; run `footnote code-index` first",
            db.display()
        )
    })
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

fn summarize(c: &Connection, def: &Def, source: Option<&str>) -> Result<SymbolImpact> {
    let (callers, _) = super::walk_impact_callers(c, &[def.id], EDIT_IMPACT_DEPTH, WALK_LIMIT)?;
    let capped = callers.len() >= WALK_CAP;
    let mut distinct: HashSet<(&str, &str, i64)> = HashSet::new();
    let (mut files, mut prod_files): (BTreeSet<&str>, BTreeSet<&str>) = Default::default();
    let (mut tests, mut depth) = (0usize, 0usize);
    let mut spread = Spread::default();
    for caller in &callers {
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
    Ok(SymbolImpact {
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
        },
        capped,
        is_test,
    })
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
    let c = open(db)?;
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
        for r in site.ranges {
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
    for (def, source) in &picked {
        out.symbols.push(summarize(&c, def, *source)?);
    }
    out.symbols.sort_by(by_radius);
    Ok(out)
}

/// The impact summary of every definition named `name` (at most 10, as `impact` finds them), for `footnote code impact`.
/// `root` is the project folder, read for a definition's first line when the signature does not show its visibility.
pub fn symbol_impacts(db: &Path, root: Option<&Path>, name: &str) -> Result<Vec<SymbolImpact>> {
    let c = open(db)?;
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
            .or_insert_with(|| root.and_then(|r| std::fs::read_to_string(r.join(&def.path)).ok()));
        out.push(summarize(&c, def, source.as_deref())?);
    }
    out.sort_by(by_radius);
    Ok(out)
}

fn split_lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

/// The old-side line ranges that turning `old` into `new` changes, 1-based within `old`: common leading and trailing
/// lines are dropped, then a greedy pass marks the old lines that are gone and where new lines are inserted.
// shortcut: greedy matching, not a minimal diff; a moved block may mark more lines than a real diff would. Upgrade to a
// Myers diff if edit ranges prove too wide.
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
    let mut left: HashMap<&str, usize> = HashMap::new();
    for &line in o {
        *left.entry(line).or_default() += 1;
    }
    let mut changed = vec![false; o.len()];
    let mut inserts: Vec<usize> = Vec::new();
    let mut i = 0usize;
    for line in n {
        if left.get(line).copied().unwrap_or(0) == 0 {
            inserts.push(i);
            continue;
        }
        while o[i] != *line {
            changed[i] = true;
            if let Some(k) = left.get_mut(o[i]) {
                *k -= 1;
            }
            i += 1;
        }
        if let Some(k) = left.get_mut(line) {
            *k -= 1;
        }
        i += 1;
    }
    for flag in &mut changed[i..] {
        *flag = true;
    }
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

fn line_at(text: &str, byte: usize) -> i64 {
    text.as_bytes()[..byte]
        .iter()
        .filter(|&&b| b == b'\n')
        .count() as i64
        + 1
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
        let mut from = cursor;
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
            let first = line_at(current, at);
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
}
