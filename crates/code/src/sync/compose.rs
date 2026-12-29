//! Compiler-graph document composition: preserving precise SCIP symbols across incremental syncs.

use super::store::Store;
use super::{DocKind, DocRow, LARGE_MIN, LARGE_SHARE, Old, hash_file, read_regular};
use crate::scip;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub(crate) fn def_names(d: &scip::Document) -> Vec<(String, &'static str, i32, String)> {
    let names: HashMap<&str, &str> = d
        .symbols
        .iter()
        .map(|s| (s.symbol.as_str(), s.display_name.as_str()))
        .collect();
    let members = crate::members(d);
    let mut v: Vec<(String, &'static str, i32, String, [i32; 4])> = d
        .occurrences
        .iter()
        .filter(|o| o.roles & scip::DEFINITION != 0 && !o.symbol.starts_with("local "))
        .map(|o| {
            let name = names
                .get(o.symbol.as_str())
                .filter(|n| !n.is_empty())
                .map_or_else(
                    || crate::short_name(&o.symbol, &members),
                    |n| (*n).to_string(),
                );
            (
                name,
                crate::kind(&o.symbol),
                o.range[0],
                o.symbol.clone(),
                o.range,
            )
        })
        .collect();
    v.sort_by_key(|x| x.4);
    v.into_iter().map(|(n, k, l, s, _)| (n, k, l, s)).collect()
}

/// Parser definition -> compiler definition of the same file. `exact`: the file is unchanged, so a definition keeps its line
/// (`(line, name, kind)`); otherwise the n-th definition of a name and kind maps to the n-th, when both sides have as many.
pub(crate) fn map_defs(
    parser: &scip::Document,
    compiler: &scip::Document,
    exact: bool,
) -> HashMap<String, String> {
    let p = def_names(parser);
    let k = def_names(compiler);
    let mut out = HashMap::new();
    if exact {
        let at: HashMap<(i32, &str, &str), &str> = k
            .iter()
            .map(|(n, kind, l, s)| ((*l, n.as_str(), *kind), s.as_str()))
            .collect();
        for (n, kind, l, s) in &p {
            if let Some(c) = at.get(&(*l, n.as_str(), *kind)) {
                out.insert(s.clone(), (*c).to_string());
            }
        }
        return out;
    }
    let group = |v: &[(String, &'static str, i32, String)]| {
        let mut g: HashMap<(String, &'static str), Vec<String>> = HashMap::new();
        for (n, kind, _, s) in v {
            g.entry((n.clone(), *kind)).or_default().push(s.clone());
        }
        g
    };
    let (gp, gk) = (group(&p), group(&k));
    for (key, ps) in gp {
        if let Some(ks) = gk.get(&key).filter(|ks| ks.len() == ps.len()) {
            out.extend(ps.into_iter().zip(ks.iter().cloned()));
        }
    }
    out
}

pub(super) fn clone_occurrence(o: &scip::Occurrence) -> scip::Occurrence {
    scip::Occurrence {
        range: o.range,
        symbol: o.symbol.clone(),
        roles: o.roles,
        enclosing: o.enclosing,
        rule: o.rule,
    }
}

/// The definitions `keep` (symbol -> name) of an old compiler document, each moved by as many lines as the nearest
/// definition above it (else below it) that both the compiler and the parser know (`mapped`, parser symbol -> compiler
/// symbol) moved. One
/// whose name is not on its moved line of `text` (the file now) was edited away: it comes back in the third list, gone.
pub(super) fn carry(
    k: &scip::Document,
    mapped: &HashMap<String, String>,
    keep: &HashMap<String, String>,
    parsed: Option<&scip::Document>,
    text: &str,
) -> (Vec<scip::Occurrence>, Vec<scip::Symbol>, Vec<String>) {
    let new_line: HashMap<&str, i32> = parsed
        .map(|p| {
            p.occurrences
                .iter()
                .filter(|o| o.roles & scip::DEFINITION != 0)
                .filter_map(|o| Some((mapped.get(&o.symbol)?.as_str(), o.range[0])))
                .collect()
        })
        .unwrap_or_default();
    let mut anchors: Vec<(i32, i32)> = k
        .occurrences
        .iter()
        .filter(|o| o.roles & scip::DEFINITION != 0)
        .filter_map(|o| {
            Some((
                o.range[0],
                new_line.get(o.symbol.as_str())?.saturating_sub(o.range[0]),
            ))
        })
        .collect();
    anchors.sort_unstable();
    let shift = |line: i32| -> i32 {
        // Above every anchor, the first one below.
        let i = anchors.partition_point(|a| a.0 <= line);
        anchors.get(i.saturating_sub(1)).map_or(0, |a| a.1)
    };
    let moved = |r: [i32; 4], d: i32| [r[0].saturating_add(d), r[1], r[2].saturating_add(d), r[3]];
    let lines: Vec<&str> = text.lines().collect();
    let names_word = |line: i32, name: &str| -> bool {
        let Some(l) = usize::try_from(line).ok().and_then(|i| lines.get(i)) else {
            return false;
        };
        l.match_indices(name).any(|(i, _)| {
            let word = |c: char| c.is_alphanumeric() || c == '_';
            !l[..i].chars().next_back().is_some_and(word)
                && !l[i + name.len()..].chars().next().is_some_and(word)
        })
    };
    let mut occ = Vec::new();
    let mut lost: HashSet<String> = HashSet::new();
    for o in k
        .occurrences
        .iter()
        .filter(|o| o.roles & scip::DEFINITION != 0)
    {
        let Some(name) = keep.get(&o.symbol) else {
            continue;
        };
        let d = shift(o.range[0]);
        // A module's definition can be the whole file (its own `read/`), with no name to look for.
        if crate::kind(&o.symbol) != "module" && !names_word(o.range[0].saturating_add(d), name) {
            lost.insert(o.symbol.clone());
            continue;
        }
        occ.push(scip::Occurrence {
            range: moved(o.range, d),
            enclosing: o.enclosing.map(|e| moved(e, d)),
            ..clone_occurrence(o)
        });
    }
    let syms = k
        .symbols
        .iter()
        .filter(|s| keep.contains_key(&s.symbol) && !lost.contains(&s.symbol))
        .map(|s| scip::Symbol {
            symbol: s.symbol.clone(),
            display_name: s.display_name.clone(),
            signature: s.signature.clone(),
        })
        .collect();
    (occ, syms, lost.into_iter().collect())
}

pub(crate) fn translate_in_place(d: &mut scip::Document, t: &HashMap<String, String>) {
    if t.is_empty() {
        return;
    }
    for o in &mut d.occurrences {
        if let Some(mapped) = t.get(&o.symbol) {
            o.symbol.clone_from(mapped);
        }
    }
    for s in &mut d.symbols {
        if let Some(mapped) = t.get(&s.symbol) {
            s.symbol.clone_from(mapped);
        }
    }
}

fn ext(p: &str) -> &str {
    p.rsplit_once('.').map_or("", |(_, e)| e)
}

type Composed = (Vec<scip::Document>, Vec<bool>, Vec<DocRow>);

/// A compiler graph after a change: each unchanged file keeps its compiler document unless the change may have moved its
/// links (it refers to a compiler symbol that no longer exists, or the parser now links its calls differently); every
/// other covered file takes its parser document, its symbols renamed to the compiler's where the definition is the same, so
/// compiler links into it stay. `None` when the change is too large to patch.
pub(super) fn compose_compiler(
    root: &Path,
    old: &Old,
    pdocs: Vec<scip::Document>,
    sha_of: &HashMap<&str, &str>,
    snap_set: &HashSet<&str>,
    digests: &HashMap<String, String>,
    store: &Store,
) -> Result<Option<Composed>> {
    let parsed: HashMap<&str, &scip::Document> =
        pdocs.iter().map(|d| (d.path.as_str(), d)).collect();
    let current_sha = |p: &str| -> Option<String> {
        if !snap_set.contains(p) {
            return None;
        }
        sha_of
            .get(p)
            .map(|s| (*s).to_string())
            .or_else(|| hash_file(root, p))
    };
    let covered_ext: HashSet<&str> = old
        .docs
        .iter()
        .filter(|(_, k, ..)| *k != DocKind::Parser)
        .map(|(p, ..)| ext(p))
        .collect();
    // Old compiler documents, and the compiler symbols that the change removed.
    let mut keep: HashMap<&str, scip::Document> = HashMap::new();
    let mut kept_sha: HashMap<&str, String> = HashMap::new();
    let mut translate_map: HashMap<String, String> = HashMap::new();
    let mut gone: HashSet<String> = HashSet::new();
    let mut moved: HashSet<&str> = HashSet::new();
    // Per changed file: the compiler's definitions the parser does not make (enum variants, fields, constants), moved with
    // the nearest definition both sides know, so links from compiler files into them stay.
    let mut carried: HashMap<&str, (Vec<scip::Occurrence>, Vec<scip::Symbol>)> = HashMap::new();
    for (path, kind, sha, _) in &old.docs {
        // A file re-parsed by an earlier sync is compared with the precise build's document again, so what only the
        // compiler defined in it is still carried over.
        let (sha, k, base) = match kind {
            DocKind::Parser => continue,
            DocKind::Compiler => (sha.clone(), store.compiler(path, sha), false),
            DocKind::Reparsed => match store.compiler_base(path) {
                Some((s, k)) => (s, Some(k), true),
                None => {
                    // What an earlier sync carried over from a compiler document that is no longer stored goes now.
                    gone.extend(old.symbols_in(path));
                    continue;
                }
            },
        };
        let sha = &sha;
        let now = current_sha(path);
        match (now, k) {
            (Some(now), Some(k)) if now == *sha && !base => {
                kept_sha.insert(path, now);
                keep.insert(path, k);
            }
            (now, k) => {
                moved.insert(path);
                if k.is_none() {
                    // No compiler document for this file (lost store): its old compiler symbols are all gone, so the
                    // files that link to them are re-parsed rather than left pointing at nothing.
                    gone.extend(old.symbols_in(path));
                }
                let mapped = match (&k, now.is_some(), parsed.get(path.as_str())) {
                    (Some(k), true, Some(p)) => map_defs(p, k, false),
                    _ => HashMap::new(),
                };
                let still: HashSet<&String> = mapped.values().collect();
                // In a file still there, a definition is gone when the parser sees fewer definitions of its name than
                // before the change; a name the parser never defined (an enum variant, a field) is carried over. Without
                // the parser's earlier view, every unmapped function and type counts as gone.
                let removed = store
                    .any_facts(path, sha)
                    .zip(parsed.get(path.as_str()))
                    .map(|(old_facts, p)| {
                        let mut n: HashMap<String, i64> = HashMap::new();
                        for name in old_facts.def_names() {
                            *n.entry(name).or_default() += 1;
                        }
                        for (name, ..) in def_names(p) {
                            if let Some(c) = n.get_mut(&name) {
                                *c -= 1;
                            }
                        }
                        n
                    });
                let exists = now.is_some();
                let has_parsed = parsed.contains_key(path.as_str());
                // A name the parser defines now but could not pair with the compiler's (a function under two `cfg`s)
                // is the parser's: the compiler's definition goes, and links into it with it.
                let parser_now: HashSet<(String, &str)> = parsed
                    .get(path.as_str())
                    .map(|p| def_names(p).into_iter().map(|x| (x.0, x.1)).collect())
                    .unwrap_or_default();
                let mut keep_defs: HashMap<String, String> = HashMap::new();
                if let Some(k) = &k {
                    for (name, kind, _, sym) in def_names(k) {
                        if still.contains(&sym) {
                            continue;
                        }
                        let is_gone = !exists
                            || !has_parsed
                            || parser_now.contains(&(name.clone(), kind))
                            || match &removed {
                                Some(r) => r.get(&name).is_some_and(|&c| c > 0),
                                None => matches!(kind, "function" | "type"),
                            };
                        if is_gone {
                            gone.insert(sym);
                        } else {
                            keep_defs.insert(sym, name);
                        }
                    }
                }
                if let (Some(k), true) = (&k, exists && !keep_defs.is_empty()) {
                    let text = read_regular(root, path)
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
                        .unwrap_or_default();
                    let (occ, syms, lost) = carry(
                        k,
                        &mapped,
                        &keep_defs,
                        parsed.get(path.as_str()).copied(),
                        &text,
                    );
                    gone.extend(lost);
                    carried.insert(path, (occ, syms));
                }
                translate_map.extend(mapped);
            }
        }
    }
    // Unchanged compiler files that the change reaches go back to the parser.
    let old_digest: HashMap<&str, &str> = old
        .docs
        .iter()
        .map(|(p, _, _, d)| (p.as_str(), d.as_str()))
        .collect();
    let mut downgrade: HashSet<&str> = HashSet::new();
    for (path, k) in &keep {
        let refers_gone = k
            .occurrences
            .iter()
            .any(|o| o.roles & scip::DEFINITION == 0 && gone.contains(&o.symbol));
        let relinked = parsed.contains_key(path)
            && old_digest.get(path).copied().filter(|d| !d.is_empty())
                != digests.get(*path).map(String::as_str);
        if refers_gone || relinked {
            downgrade.insert(path);
        }
    }
    let total = old.docs.len().max(pdocs.len());
    let new_files = pdocs
        .iter()
        .filter(|d| !old_digest.contains_key(d.path.as_str()))
        .count();
    let reparsing = moved.len() + downgrade.len() + new_files;
    if reparsing > LARGE_MIN.max((total as f64 * LARGE_SHARE) as usize) {
        return Ok(None);
    }
    // Every file with a compiler document: its parser definitions renamed to the compiler's (same line, name and kind).
    for (path, k) in &keep {
        if let Some(p) = parsed.get(path) {
            translate_map.extend(map_defs(p, k, true));
        }
    }
    drop(parsed);
    let old_kind: HashMap<&str, DocKind> =
        old.docs.iter().map(|(q, k, ..)| (q.as_str(), *k)).collect();
    let mut parsed_owned: HashMap<String, scip::Document> = HashMap::with_capacity(pdocs.len());
    let mut ppaths: Vec<String> = Vec::with_capacity(pdocs.len());
    for d in pdocs {
        ppaths.push(d.path.clone());
        parsed_owned.insert(d.path.clone(), d);
    }
    let mut docs = Vec::with_capacity(old.docs.len().max(ppaths.len()));
    let mut flags = Vec::with_capacity(old.docs.len().max(ppaths.len()));
    let mut rows = Vec::with_capacity(old.docs.len().max(ppaths.len()));
    let mut placed: HashSet<&str> = HashSet::new();
    let mut place = |path: &str,
                     docs: &mut Vec<scip::Document>,
                     flags: &mut Vec<bool>,
                     rows: &mut Vec<DocRow>| {
        let digest = digests.get(path).cloned().unwrap_or_default();
        if !downgrade.contains(path)
            && let Some(k) = keep.remove(path)
        {
            docs.push(k);
            flags.push(true);
            rows.push(DocRow {
                path: path.to_string(),
                kind: DocKind::Compiler,
                sha: kept_sha.get(path).cloned().unwrap_or_default(),
                digest,
            });
            return;
        }
        let Some(mut p) = parsed_owned.remove(path) else {
            return; // deleted, or a compiler file the parser cannot read: its rows go
        };
        let was = old_kind.get(path).copied();
        let covered = match was {
            Some(DocKind::Parser) => false,
            Some(_) => true,
            None => covered_ext.contains(ext(path)),
        };
        // Uncovered files are written as a fresh compiler build writes them: parser symbols, no renaming.
        if covered {
            translate_in_place(&mut p, &translate_map);
            if let Some((occ, syms)) = carried.remove(path) {
                p.occurrences.extend(occ);
                p.symbols.extend(syms);
            }
        }
        docs.push(p);
        flags.push(false);
        rows.push(DocRow {
            path: path.to_string(),
            kind: if covered {
                DocKind::Reparsed
            } else {
                DocKind::Parser
            },
            sha: sha_of
                .get(path)
                .map_or_else(String::new, |s| (*s).to_string()),
            digest,
        });
    };
    for (path, ..) in &old.docs {
        if placed.insert(path.as_str()) {
            place(path, &mut docs, &mut flags, &mut rows);
        }
    }
    for path in &ppaths {
        if placed.insert(path.as_str()) {
            place(path, &mut docs, &mut flags, &mut rows);
        }
    }
    Ok(Some((docs, flags, rows)))
}
