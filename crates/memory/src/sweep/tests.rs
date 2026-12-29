//! Parity and cost tests for the #436 and #478 sweep changes. The `reference_*` helpers are the
//! code as it was before the change; the new paths must return exactly what these return.

use super::*;
use crate::params;
use crate::test_alloc::count_allocs;

// ---- Reference (pre-#436) implementations -------------------------------------------------------

fn reference_split_code_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if c.is_ascii_uppercase() && !cur.is_empty() {
            let prev_lower = i > 0 && chars[i - 1].is_ascii_lowercase();
            let next_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if prev_lower || (i > 0 && chars[i - 1].is_ascii_uppercase() && next_lower) {
                out.push(std::mem::take(&mut cur));
            }
        }
        cur.push(c.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn reference_char_bigrams(s: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = s.to_ascii_lowercase().chars().collect();
    chars.windows(2).map(|w| (w[0], w[1])).collect()
}

fn reference_identifier_similarity(a: &str, b: &str) -> u32 {
    if a == b {
        return 1000;
    }
    let a_low = a.to_ascii_lowercase();
    let b_low = b.to_ascii_lowercase();
    if a_low == b_low {
        return 950;
    }
    let ta: HashSet<String> = reference_split_code_tokens(a).into_iter().collect();
    let tb: HashSet<String> = reference_split_code_tokens(b).into_iter().collect();
    let tok_score = if ta.is_empty() || tb.is_empty() {
        0
    } else {
        let inter = ta.intersection(&tb).count() as u32;
        let union = ta.union(&tb).count() as u32;
        (inter * 600) / union.max(1)
    };
    let ba = reference_char_bigrams(&a_low);
    let bb = reference_char_bigrams(&b_low);
    let bigram_score = if ba.is_empty() || bb.is_empty() {
        0
    } else {
        let inter = ba.intersection(&bb).count() as u32;
        let union = ba.union(&bb).count() as u32;
        (inter * 300) / union.max(1)
    };
    let affix_bonus = if a_low.len() >= 4
        && b_low.len() >= 4
        && (a_low.starts_with(&b_low)
            || b_low.starts_with(&a_low)
            || a_low.ends_with(&b_low)
            || b_low.ends_with(&a_low))
    {
        150
    } else {
        0
    };
    tok_score + bigram_score + affix_bonus
}

fn reference_scip_matches_qualifier(scip: &str, qualifier: &str) -> bool {
    for sep_before in ['/', ' ', '#', '.', ':', '`'] {
        for sep_after in ['/', '#', '.', ':', '`'] {
            let needle = format!("{sep_before}{qualifier}{sep_after}");
            if scip.contains(&needle) {
                return true;
            }
        }
    }
    false
}

impl RepoAnchorContext {
    fn reference_symbol_candidate_matches(&self, sym: &GraphSymbol, qualifiers: &[&str]) -> bool {
        qualifiers.iter().all(|q| {
            reference_scip_matches_qualifier(&sym.scip, q)
                || path_matches_qualifier(&sym.path, q)
                || self
                    .symbols_by_file
                    .get(&sym.path)
                    .is_some_and(|names| names.iter().any(|n| n == q))
        })
    }

    /// Step 5 of the old `suggest_path_renames` (stem/directory similarity), on its own.
    fn reference_stem_renames(&self, missing: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let ext = path_ext(missing);
        let missing_stem = path_stem(missing);
        let missing_dir = path_parent(missing);
        let mut scored: Vec<(u32, &String)> = Vec::new();
        for cand in &self.live_files {
            if cand == missing || out.contains(cand) {
                continue;
            }
            if !ext.is_empty() && !path_ext(cand).eq_ignore_ascii_case(ext) {
                continue;
            }
            let mut score = reference_identifier_similarity(missing_stem, path_stem(cand));
            if !missing_dir.is_empty() && path_parent(cand) == missing_dir {
                score += 120;
            }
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

    fn reference_suggest_symbol_renames(
        &self,
        missing: &str,
        focus_files: &[String],
    ) -> Vec<String> {
        if !self.has_code_graph {
            return vec![];
        }
        let (qualifiers, tail) = parse_symbol_anchor(missing);
        let focus_set: HashSet<&str> = focus_files.iter().map(String::as_str).collect();
        let mut candidates: HashMap<String, (u32, bool)> = HashMap::new();

        for (name, defs) in &self.symbols_by_name {
            if name == tail {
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
            let qual_match = !qualifiers.is_empty()
                && live_defs
                    .iter()
                    .any(|d| self.reference_symbol_candidate_matches(d, &qualifiers));
            let base_score = reference_identifier_similarity(tail, name);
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

    /// The old `load_code_graph` row loading: SQL `ORDER BY`, `contains` guards, same sort/dedup.
    fn reference_load_code_graph(&mut self, db_path: &std::path::Path) -> Result<()> {
        let c = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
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
            let mut stmt = c.prepare(OLD_SYMBOLS_SQL)?;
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
                if kind == "module" {
                    let entry = self.module_files.entry(name).or_default();
                    if !entry.contains(&path) {
                        entry.push(path);
                    }
                    continue;
                }
                let syms_in_file = self.symbols_by_file.entry(path.clone()).or_default();
                if !syms_in_file.contains(&name) {
                    syms_in_file.push(name.clone());
                }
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
}

const OLD_SYMBOLS_SQL: &str = "SELECT name, kind, scip, file_id, coalesce(line, 0)
                 FROM symbols
                 WHERE file_id IS NOT NULL
                 ORDER BY name, file_id, line";
const NEW_SYMBOLS_SQL: &str = "SELECT name, kind, scip, file_id, coalesce(line, 0)
                 FROM symbols
                 WHERE file_id IS NOT NULL";

// ---- Fixtures -----------------------------------------------------------------------------------

/// Small deterministic generator (no `rand` dependency); the same numbers on every run.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n
    }
}

const WORDS: &[&str] = &[
    "memory",
    "pack",
    "build",
    "load",
    "sweep",
    "anchor",
    "graph",
    "code",
    "token",
    "scan",
    "index",
    "store",
    "Foo",
    "HTTPServer",
    "getUserName",
    "parse",
    "args",
    "x",
    "Id",
    "XMLHttp",
    "naïve",
    "café",
    "v2",
    "42",
];
const JOINERS: &[&str] = &["_", "", "-", ".", "::"];

fn identifier(rng: &mut Lcg) -> String {
    let n = 1 + rng.next(4);
    let mut out = String::new();
    for i in 0..n {
        if i > 0 {
            out.push_str(JOINERS[rng.next(JOINERS.len())]);
        }
        out.push_str(WORDS[rng.next(WORDS.len())]);
    }
    out
}

fn identifiers(count: usize, seed: u64) -> Vec<String> {
    let mut rng = Lcg(seed);
    let mut out: Vec<String> = ["", "a", "ab", "_", "__init__", "ÉLAN", "Memory", "memory"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    while out.len() < count {
        out.push(identifier(&mut rng));
    }
    out
}

/// A context with synthetic live files and symbols, and no disk access beyond `load`.
fn synthetic_context(symbols: usize, files: usize) -> (tempfile::TempDir, RepoAnchorContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = RepoAnchorContext::load(dir.path(), None).unwrap();
    let mut rng = Lcg(7);
    let dirs = [
        "src",
        "crates/memory/src",
        "crates/code/src",
        "tests",
        "docs",
    ];
    ctx.live_files = (0..files)
        .map(|i| {
            let ext = ["rs", "rs", "md", "ts"][rng.next(4)];
            let d = dirs[rng.next(dirs.len())];
            format!(
                "{d}/{}_{i}.{ext}",
                identifier(&mut rng).replace(['.', ':'], "_")
            )
        })
        .collect();
    ctx.live_file_set = ctx.live_files.iter().cloned().collect();
    ctx.has_code_graph = true;
    for name in identifiers(symbols, 11) {
        let n_defs = 1 + rng.next(3);
        for _ in 0..n_defs {
            // One in five definitions points at a file that no longer exists.
            let path = if rng.next(5) == 0 {
                "gone/deleted.rs".to_string()
            } else {
                ctx.live_files[rng.next(files)].clone()
            };
            ctx.symbols_by_file
                .entry(path.clone())
                .or_default()
                .push(name.clone());
            ctx.symbols_by_name
                .entry(name.clone())
                .or_default()
                .push(GraphSymbol {
                    scip: format!("rust-analyzer cargo footnote 0.1 {path}/{name}#"),
                    path,
                    line: rng.next(500) as i64,
                });
        }
    }
    for names in ctx.symbols_by_file.values_mut() {
        names.sort_unstable();
        names.dedup();
    }
    (dir, ctx)
}

// ---- Parity -------------------------------------------------------------------------------------

#[test]
fn code_token_spans_match_the_old_tokenizer() {
    for s in identifiers(400, 1).iter().map(String::as_str).chain([
        "parseHTTPResponse",
        "ABCdef",
        "aBC",
        "A",
        "x1Y2z",
        "naïveCafé_É",
        "   ",
    ]) {
        let low = s.to_ascii_lowercase();
        let mut got = Vec::new();
        for_each_code_token_span(s, |a, e| got.push(low[a..e].to_string()));
        assert_eq!(got, reference_split_code_tokens(s), "tokens of {s:?}");
    }
}

#[test]
fn prepared_similarity_equals_old_score_on_every_pair() {
    let names = identifiers(500, 2);
    let targets = identifiers(60, 3);
    let mut pairs = 0u32;
    let mut accepted = 0u32;
    for t in &targets {
        let prepared = PreparedIdentifier::new(t);
        for n in &names {
            let want = reference_identifier_similarity(t, n);
            assert_eq!(prepared.similarity(n), want, "similarity({t:?}, {n:?})");
            for floor in [0, 180, 200, 320, 360, 2000] {
                match prepared.similarity_at_least(n, floor) {
                    Some(got) => {
                        assert_eq!(got, want, "similarity_at_least({t:?}, {n:?}, {floor})")
                    }
                    None => assert!(
                        want < floor,
                        "pruned {t:?} vs {n:?} at {floor}: score {want}"
                    ),
                }
            }
            pairs += 1;
            accepted += u32::from(want >= 180);
        }
    }
    assert!(pairs > 25_000);
    assert!(accepted > 100, "fixture should include real matches");
}

#[test]
fn scip_qualifier_scan_equals_the_format_needle_search() {
    let alphabet: Vec<&str> = vec![
        "/", " ", "#", ".", ":", "`", "foo", "fo", "o", "é", "élan", "x", "aa", "a",
    ];
    let qualifiers = ["foo", "o", "aa", "a", "é", "élan", "", "x.", "fo/o", "zzz"];
    let mut rng = Lcg(5);
    let mut positives = 0u32;
    for _ in 0..4000 {
        let len = rng.next(9);
        let scip: String = (0..len)
            .map(|_| alphabet[rng.next(alphabet.len())])
            .collect();
        for q in qualifiers {
            let want = reference_scip_matches_qualifier(&scip, q);
            assert_eq!(scip_matches_qualifier(&scip, q), want, "{scip:?} / {q:?}");
            positives += u32::from(want);
        }
    }
    assert!(positives > 100, "fixture should include real matches");
}

#[test]
fn symbol_rename_suggestions_equal_the_old_ranking() {
    let (_dir, ctx) = synthetic_context(700, 240);
    let focus_a: Vec<String> = ctx.live_files.iter().take(30).cloned().collect();
    let focus_b: Vec<String> = vec!["gone/deleted.rs".to_string(), "nowhere.rs".to_string()];
    let missing = [
        "parse_args",
        "memory_pack",
        "memory::build_pack",
        "Foo.getUserName",
        "crate::memory::load_graph()",
        "::weird",
        "src::index_store",
        "xmlhttp",
        "naive_cafe",
        "completely_unrelated_zzz",
    ];
    let mut non_empty = 0u32;
    for m in missing {
        for focus in [&[][..], &focus_a[..], &focus_b[..]] {
            let want = ctx.reference_suggest_symbol_renames(m, focus);
            let got = ctx.suggest_symbol_renames(m, focus);
            assert_eq!(
                got,
                want,
                "suggest_symbol_renames({m:?}, {} focus files)",
                focus.len()
            );
            non_empty += u32::from(!want.is_empty());
        }
    }
    assert!(
        non_empty >= 6,
        "fixture should produce suggestions, got {non_empty}"
    );
}

#[test]
fn path_rename_suggestions_equal_the_old_ranking() {
    let (_dir, mut ctx) = synthetic_context(10, 900);
    // Real stems with a typo/rename, so the stem similarity has something to find.
    let live = ctx.live_files.clone();
    let mut non_empty = 0u32;
    for (i, base) in live.iter().step_by(40).enumerate() {
        let (dir, file) = base.rsplit_once('/').unwrap();
        let (stem, ext) = file.rsplit_once('.').unwrap();
        for missing in [
            format!("{dir}/{stem}x.{ext}"),
            format!("old_dir/{stem}.{ext}x").replace(&format!(".{ext}x"), &format!(".{ext}")),
            format!("{dir}/{}.{ext}", stem.to_ascii_uppercase()),
            format!("{dir}/renamed_{i}_{stem}.{ext}"),
        ] {
            ctx.by_basename.remove(missing.rsplit('/').next().unwrap());
            if ctx.live_file_set.contains(&missing) {
                continue;
            }
            let want = ctx.reference_stem_renames(&missing);
            assert_eq!(ctx.suggest_path_renames(&missing, &[]), want, "{missing}");
            non_empty += u32::from(!want.is_empty());
        }
    }
    assert!(
        non_empty >= 10,
        "fixture should produce suggestions, got {non_empty}"
    );
}

#[test]
fn load_code_graph_without_order_by_loads_the_same_graph() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT NOT NULL, sha256 TEXT NOT NULL);
         CREATE TABLE symbols (name TEXT NOT NULL, kind TEXT NOT NULL, scip TEXT NOT NULL, file_id INTEGER, line INTEGER);
         INSERT INTO files (id, path, sha256) VALUES (1, './src/b.rs', 'abc'), (2, 'src\\a.rs', 'def'), (3, 'src/c.rs', 'ghi');",
    )
    .unwrap();
    let mut rng = Lcg(9);
    let kinds = ["function", "struct", "module", "function"];
    conn.execute_batch("BEGIN").unwrap();
    for _ in 0..600 {
        let name = &identifiers(40, 4)[rng.next(40)];
        let kind = kinds[rng.next(kinds.len())];
        let file = 1 + rng.next(4); // file 4 does not exist: skipped by both versions
        let line: Option<usize> = (rng.next(6) != 0).then(|| rng.next(30));
        conn.execute(
            "INSERT INTO symbols (name, kind, scip, file_id, line) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                name,
                kind,
                format!("scip /{name}#{}", rng.next(3)),
                file as i64,
                line.map(|l| l as i64)
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO symbols (name, kind, scip, file_id, line) VALUES ('orphan', 'function', 's', NULL, 1)",
        [],
    )
    .unwrap();
    conn.execute_batch("COMMIT").unwrap();
    drop(conn);

    let mut old = RepoAnchorContext::load(dir.path(), None).unwrap();
    old.reference_load_code_graph(&db).unwrap();
    let mut new = RepoAnchorContext::load(dir.path(), None).unwrap();
    new.load_code_graph(&db).unwrap();

    assert!(new.has_code_graph);
    assert_eq!(new.graph_files, old.graph_files);
    assert_eq!(new.symbols_by_file, old.symbols_by_file);
    assert_eq!(new.module_files, old.module_files);
    let view = |c: &RepoAnchorContext| {
        let mut v: Vec<(String, Vec<(String, i64)>)> = c
            .symbols_by_name
            .iter()
            .map(|(k, defs)| {
                // Same path+line entries may differ in scip order; compare as a multiset per slot.
                let mut d: Vec<(String, i64)> =
                    defs.iter().map(|d| (d.path.clone(), d.line)).collect();
                d.sort();
                (k.clone(), d)
            })
            .collect();
        v.sort();
        v
    };
    assert_eq!(view(&new), view(&old));
    // The order seen by callers is by (path, line) in both.
    for defs in new.symbols_by_name.values() {
        assert!(
            defs.windows(2)
                .all(|w| (&w[0].path, w[0].line) <= (&w[1].path, w[1].line))
        );
    }
    assert!(!new.symbols_by_file.is_empty() && !new.module_files.is_empty());
}

#[test]
fn symbols_query_no_longer_needs_a_temp_sort() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE symbols (name TEXT NOT NULL, kind TEXT NOT NULL, scip TEXT NOT NULL, file_id INTEGER, line INTEGER);",
    )
    .unwrap();
    let plan = |sql: &str| -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let old = plan(OLD_SYMBOLS_SQL);
    let new = plan(NEW_SYMBOLS_SQL);
    eprintln!("#436 symbols query plan\n  before: {old}\n  after:  {new}");
    assert!(old.contains("TEMP B-TREE"), "{old}");
    assert!(!new.contains("TEMP B-TREE"), "{new}");
}

#[test]
fn disk_text_lends_cached_text_without_cloning_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/a.rs"),
        "x".repeat(64 * 1024) + " needle",
    )
    .unwrap();
    let ctx = RepoAnchorContext::load(dir.path(), None).unwrap();
    // First call reads and caches; later calls must not copy the 64 KB file.
    assert!(ctx.disk_text("src/a.rs", |t| {
        t.is_some_and(|t| has_ascii_word(t, "needle"))
    }));
    let (hit, allocs) = count_allocs(|| {
        (0..100)
            .filter(|_| ctx.disk_text("src/a.rs", |t| t.is_some_and(|t| t.ends_with("needle"))))
            .count()
    });
    assert_eq!(hit, 100);
    assert_eq!(allocs, 0, "cached disk_text must not allocate");
    assert!(!ctx.disk_text("src/missing.rs", |t| t.is_some()));
    assert!(!ctx.disk_text("../escape.rs", |t| t.is_some()));
}

// ---- Cost (run with `--nocapture` for the numbers) ----------------------------------------------

#[test]
fn sweep_allocation_report() {
    let (_dir, ctx) = synthetic_context(2000, 3000);
    let focus: Vec<String> = ctx.live_files.iter().take(20).cloned().collect();

    let missing = "memory::build_pack";
    let (want, old_sym) = count_allocs(|| ctx.reference_suggest_symbol_renames(missing, &focus));
    let (got, new_sym) = count_allocs(|| ctx.suggest_symbol_renames(missing, &focus));
    assert_eq!(got, want);

    let missing_path = "crates/memory/src/memory_pack_index.rs";
    let (want, old_path) = count_allocs(|| ctx.reference_stem_renames(missing_path));
    let (got, new_path) = count_allocs(|| ctx.suggest_path_renames(missing_path, &[]));
    assert_eq!(got, want);

    let scips: Vec<&str> = ctx
        .symbols_by_name
        .values()
        .flatten()
        .map(|d| d.scip.as_str())
        .collect();
    let (old_hits, old_scip) = count_allocs(|| {
        scips
            .iter()
            .filter(|s| reference_scip_matches_qualifier(s, "memory"))
            .count()
    });
    let (new_hits, new_scip) = count_allocs(|| {
        scips
            .iter()
            .filter(|s| scip_matches_qualifier(s, "memory"))
            .count()
    });
    assert_eq!(new_hits, old_hits);

    eprintln!(
        "#436 sweep allocations (2000 symbols, ~{} defs, 3000 live files)\n  \
         suggest_symbol_renames:      before {old_sym:>8}  after {new_sym:>6}\n  \
         suggest_path_renames step 5: before {old_path:>8}  after {new_path:>6}\n  \
         scip_matches_qualifier x{}: before {old_scip:>8}  after {new_scip:>6}",
        scips.len(),
        scips.len(),
    );
    assert!(new_sym * 5 < old_sym, "symbols: {new_sym} vs {old_sym}");
    assert!(new_path * 5 < old_path, "paths: {new_path} vs {old_path}");
    assert_eq!(new_scip, 0);
}

// ---- #478 stage helpers and byte-identical report parity ----------------------------------------

fn reference_sweep_stale_anchors_multi(
    c: &Connection,
    projects: &[(&str, &RepoAnchorContext)],
) -> Result<Value> {
    let mut normalized: Vec<(String, &RepoAnchorContext)> = projects
        .iter()
        .filter_map(|(name, ctx)| {
            let norm = normalize_scope(name);
            (!norm.is_empty() && norm != "personal" && norm != "global").then_some((norm, *ctx))
        })
        .collect();
    normalized.sort_by(|a, b| a.0.cmp(&b.0));

    let projects_checked: Vec<Value> = normalized
        .iter()
        .map(|(name, ctx)| {
            json!({
                "project": name,
                "root": ctx.root.to_string_lossy().replace('\\', "/"),
                "code_graph": ctx.has_code_graph,
                "code_graph_origin": ctx.code_graph_origin,
                "live_files": ctx.live_files.len(),
            })
        })
        .collect();

    if normalized.is_empty() {
        return Ok(json!({
            "projects_checked": projects_checked,
            "counts": {
                "checked_memories": 0,
                "checked_anchors": 0,
                "stale_memories": 0,
                "stale_anchors": 0,
                "missing_paths": 0,
                "missing_symbols": 0,
                "skipped_symbols_no_graph": 0,
                "skipped_non_code": 0,
            },
            "stale": [],
            "changed": false,
            "how": "Nothing was changed. Pass `--root <repo>` or register a project to check code anchors.",
        }));
    }

    let scopes: Vec<String> = normalized.iter().map(|(n, _)| n.clone()).collect();
    let rows = load_anchored_memories(c, &scopes)?;
    let row_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let tags_map = tags_for_ids(c, &row_ids)?;
    let ctx_by_project: HashMap<&str, &RepoAnchorContext> = normalized
        .iter()
        .map(|(n, ctx)| (n.as_str(), *ctx))
        .collect();

    let mut checked_memories = 0usize;
    let mut checked_anchors = 0usize;
    let mut stale_anchors_total = 0usize;
    let mut missing_paths = 0usize;
    let mut missing_symbols = 0usize;
    let mut skipped_symbols_no_graph = 0usize;
    let mut skipped_non_code = 0usize;
    let mut stale_entries = Vec::new();

    for row in rows {
        let targets: Vec<&RepoAnchorContext> = if row.scope == "global" {
            normalized.iter().map(|(_, ctx)| *ctx).collect()
        } else if let Some(&ctx) = ctx_by_project.get(row.scope.as_str()) {
            vec![ctx]
        } else {
            continue;
        };
        if targets.is_empty() {
            continue;
        }
        checked_memories += 1;

        let mut live_anchors: Vec<String> = Vec::new();
        let mut live_symbol_paths: Vec<String> = Vec::new();
        let mut live_file_anchors: Vec<String> = Vec::new();
        let mut stale_raw: Vec<(String, AnchorKind, &'static str)> = Vec::new();

        for anc in &row.anchors {
            let kind = classify_anchor(anc);
            match kind {
                AnchorKind::NonCode => {
                    skipped_non_code += 1;
                    continue;
                }
                AnchorKind::Path => {
                    checked_anchors += 1;
                    let mut is_live = false;
                    for ctx in &targets {
                        if let AnchorCheck::Live { .. } = ctx.check_path(anc) {
                            is_live = true;
                            break;
                        }
                    }
                    if is_live {
                        live_anchors.push(anc.clone());
                        live_file_anchors.push(anc.clone());
                    } else {
                        stale_raw.push((anc.clone(), AnchorKind::Path, "missing_path"));
                    }
                }
                AnchorKind::Symbol => {
                    let mut is_live = false;
                    let mut checked_any = false;
                    let mut last_reason = "missing_symbol";
                    for ctx in &targets {
                        match ctx.check_symbol(anc) {
                            AnchorCheck::Live { resolved_paths } => {
                                is_live = true;
                                checked_any = true;
                                for p in resolved_paths {
                                    if !live_symbol_paths.contains(&p) {
                                        live_symbol_paths.push(p);
                                    }
                                }
                                break;
                            }
                            AnchorCheck::Stale { reason } => {
                                checked_any = true;
                                last_reason = reason;
                            }
                            AnchorCheck::SkippedNoGraph => {}
                        }
                    }
                    if !checked_any {
                        skipped_symbols_no_graph += 1;
                    } else {
                        checked_anchors += 1;
                        if is_live {
                            live_anchors.push(anc.clone());
                        } else {
                            stale_raw.push((anc.clone(), AnchorKind::Symbol, last_reason));
                        }
                    }
                }
            }
        }

        if stale_raw.is_empty() {
            continue;
        }

        let mut focus_files = live_file_anchors;
        for p in &live_symbol_paths {
            if !focus_files.contains(p) {
                focus_files.push(p.clone());
            }
        }

        let mut stale_json = Vec::with_capacity(stale_raw.len());
        let mut first_stale: Option<(String, Option<String>)> = None;
        for (anc, kind, reason) in stale_raw {
            stale_anchors_total += 1;
            let mut suggestions = Vec::new();
            match kind {
                AnchorKind::Path => {
                    missing_paths += 1;
                    for ctx in &targets {
                        for s in ctx.suggest_path_renames(&anc, &live_symbol_paths) {
                            if !suggestions.contains(&s)
                                && suggestions.len() < SWEEP_MAX_SUGGESTIONS
                            {
                                suggestions.push(s);
                            }
                        }
                    }
                    for s in &suggestions {
                        if !focus_files.contains(s) {
                            focus_files.push(s.clone());
                        }
                    }
                }
                AnchorKind::Symbol => {
                    missing_symbols += 1;
                    for ctx in &targets {
                        for s in ctx.suggest_symbol_renames(&anc, &focus_files) {
                            if !suggestions.contains(&s)
                                && suggestions.len() < SWEEP_MAX_SUGGESTIONS
                            {
                                suggestions.push(s);
                            }
                        }
                    }
                }
                AnchorKind::NonCode => {}
            }
            if first_stale.is_none() {
                first_stale = Some((anc.clone(), suggestions.first().cloned()));
            }
            stale_json.push(json!({
                "anchor": anc,
                "kind": kind.as_str(),
                "reason": reason,
                "suggestions": suggestions,
            }));
        }

        let (first_anc, first_sug) = first_stale.unwrap_or_default();
        stale_entries.push(json!({
            "id": row.id,
            "kind": row.kind,
            "scope": row.scope,
            "observed_at": row.observed_at,
            "tags": tags_map.get(&row.id).cloned().unwrap_or_default(),
            "text": row.text,
            "live_anchors": live_anchors,
            "stale_anchors": stale_json,
            "actions": format_stale_actions(row.id, &first_anc, first_sug.as_deref()),
        }));
    }

    Ok(json!({
        "projects_checked": projects_checked,
        "counts": {
            "checked_memories": checked_memories,
            "checked_anchors": checked_anchors,
            "stale_memories": stale_entries.len(),
            "stale_anchors": stale_anchors_total,
            "missing_paths": missing_paths,
            "missing_symbols": missing_symbols,
            "skipped_symbols_no_graph": skipped_symbols_no_graph,
            "skipped_non_code": skipped_non_code,
        },
        "stale": stale_entries,
        "changed": false,
        "how": "Nothing was changed. Re-anchor with `footnote memory-clean --reanchor <id> --from <old> --to <new>` (undo with `--undo-reanchor <id>`), replace with `--supersede <id> --text \"...\"`, or soft-archive with `--archive <id>` (`footnote memory-restore <id>` brings archived or superseded memories back).",
    }))
}

fn empty_repo_context(has_code_graph: bool) -> (tempfile::TempDir, RepoAnchorContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = RepoAnchorContext::load(dir.path(), None).unwrap();
    ctx.has_code_graph = has_code_graph;
    (dir, ctx)
}

fn add_live_file(ctx: &mut RepoAnchorContext, path: &str) {
    if ctx.live_file_set.insert(path.to_string()) {
        ctx.live_files.push(path.to_string());
    }
}

fn add_symbol(ctx: &mut RepoAnchorContext, name: &str, path: &str, line: i64) {
    ctx.symbols_by_name
        .entry(name.to_string())
        .or_default()
        .push(GraphSymbol {
            scip: format!("rust-analyzer cargo footnote 0.1 {path}/{name}#"),
            path: path.to_string(),
            line,
        });
    let names = ctx.symbols_by_file.entry(path.to_string()).or_default();
    if !names.contains(&name.to_string()) {
        names.push(name.to_string());
        names.sort_unstable();
    }
}

#[test]
fn sweep_counts_to_json_preserves_keys_and_order() {
    let zero = SweepCounts::default().to_json();
    assert_eq!(
        serde_json::to_string(&zero).unwrap(),
        serde_json::to_string(&json!({
            "checked_memories": 0,
            "checked_anchors": 0,
            "stale_memories": 0,
            "stale_anchors": 0,
            "missing_paths": 0,
            "missing_symbols": 0,
            "skipped_symbols_no_graph": 0,
            "skipped_non_code": 0,
        }))
        .unwrap()
    );

    let populated = SweepCounts {
        checked_memories: 1,
        checked_anchors: 2,
        stale_memories: 3,
        stale_anchors: 4,
        missing_paths: 5,
        missing_symbols: 6,
        skipped_symbols_no_graph: 7,
        skipped_non_code: 8,
    }
    .to_json();
    assert_eq!(populated["checked_memories"], 1);
    assert_eq!(populated["checked_anchors"], 2);
    assert_eq!(populated["stale_memories"], 3);
    assert_eq!(populated["stale_anchors"], 4);
    assert_eq!(populated["missing_paths"], 5);
    assert_eq!(populated["missing_symbols"], 6);
    assert_eq!(populated["skipped_symbols_no_graph"], 7);
    assert_eq!(populated["skipped_non_code"], 8);
}

#[test]
fn collect_suggestions_dedups_caps_and_stops_early() {
    assert_eq!(
        collect_suggestions(["b", "a", "b", "c", "d"].into_iter().map(str::to_string), 3),
        vec!["b", "a", "c"]
    );
    let zero_pulled = std::cell::Cell::new(0usize);
    assert!(
        collect_suggestions(
            ["a", "b"].into_iter().map(|s| {
                zero_pulled.set(zero_pulled.get() + 1);
                s.to_string()
            }),
            0
        )
        .is_empty()
    );
    assert_eq!(zero_pulled.get(), 0);
    assert!(collect_suggestions(std::iter::empty::<String>(), 3).is_empty());

    let pulled = std::cell::Cell::new(0usize);
    let out = collect_suggestions(
        ["a", "a", "b", "c", "d"].into_iter().map(|s| {
            pulled.set(pulled.get() + 1);
            s.to_string()
        }),
        2,
    );
    assert_eq!(out, vec!["a", "b"]);
    assert_eq!(pulled.get(), 3);
}

#[test]
fn normalize_sweep_projects_and_targets_for_scope_preserve_order_and_duplicates() {
    let (_d1, c1) = empty_repo_context(false);
    let (_d2, c2) = empty_repo_context(false);
    let (_d3, c3) = empty_repo_context(false);
    let (_dx, cx) = empty_repo_context(false);

    let normalized = normalize_sweep_projects(&[
        (" Beta ", &c1),
        ("ALPHA", &c2),
        ("user", &cx),
        ("global", &cx),
        ("personal", &cx),
        ("", &cx),
        ("alpha", &c3),
    ]);
    assert_eq!(
        normalized
            .iter()
            .map(|(s, _)| s.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "alpha", "beta"]
    );
    assert!(std::ptr::eq(normalized[0].1, &c2));
    assert!(std::ptr::eq(normalized[1].1, &c3));
    assert!(std::ptr::eq(normalized[2].1, &c1));

    let all_targets: Vec<&RepoAnchorContext> = normalized.iter().map(|(_, ctx)| *ctx).collect();
    let by_project: HashMap<&str, &RepoAnchorContext> = normalized
        .iter()
        .map(|(n, ctx)| (n.as_str(), *ctx))
        .collect();

    let alpha_targets = targets_for_scope("alpha", &all_targets, &by_project);
    assert_eq!(alpha_targets.len(), 1);
    assert!(std::ptr::eq(alpha_targets[0], &c3));

    let global_targets = targets_for_scope("global", &all_targets, &by_project);
    assert_eq!(global_targets.len(), 3);
    assert!(std::ptr::eq(global_targets[0], &c2));
    assert!(std::ptr::eq(global_targets[1], &c3));
    assert!(std::ptr::eq(global_targets[2], &c1));

    assert!(targets_for_scope("unknown", &all_targets, &by_project).is_empty());
}

#[test]
fn check_row_anchors_handles_non_code_paths_and_multi_target_symbols() {
    let (_d1, mut c1) = empty_repo_context(true);
    let (_d2, mut c2) = empty_repo_context(true);
    let (_d3, mut c3) = empty_repo_context(true);
    let (_dn, no_graph) = empty_repo_context(false);

    add_live_file(&mut c2, "src/present_in_c2.rs");
    add_live_file(&mut c1, "src/deleted_later.rs");
    add_live_file(&mut c2, "src/live_first.rs");
    add_live_file(&mut c3, "src/live_second.rs");

    // sym_deleted has a definition in c1 pointing at a gone file; c2 misses it completely.
    add_symbol(&mut c1, "sym_deleted", "src/gone.rs", 10);
    // sym_multi is stale in c1, live in c2 and c3 -> first live (c2) wins.
    add_symbol(&mut c1, "sym_multi", "src/gone.rs", 10);
    add_symbol(&mut c2, "sym_multi", "src/live_first.rs", 20);
    add_symbol(&mut c3, "sym_multi", "src/live_second.rs", 30);
    // sym_same_file resolves to the same file as sym_multi in c2 -> deduplicated in live_symbol_paths.
    add_symbol(&mut c2, "sym_same_file", "src/live_first.rs", 40);

    let mut counts = SweepCounts::default();
    let anchors = vec![
        "#86".to_string(),
        "err:ENOENT".to_string(),
        "src/present_in_c2.rs".to_string(),
        "src/missing.rs".to_string(),
        "sym_multi".to_string(),
        "sym_same_file".to_string(),
    ];
    let checked = check_row_anchors(&anchors, &[&c1, &c2, &c3], &mut counts);
    assert_eq!(counts.skipped_non_code, 2);
    assert_eq!(counts.checked_anchors, 4);
    assert_eq!(counts.skipped_symbols_no_graph, 0);
    assert_eq!(counts.checked_memories, 0);
    assert_eq!(counts.stale_memories, 0);
    assert_eq!(counts.stale_anchors, 0);
    assert_eq!(counts.missing_paths, 0);
    assert_eq!(counts.missing_symbols, 0);
    assert_eq!(
        checked.live_anchors,
        vec!["src/present_in_c2.rs", "sym_multi", "sym_same_file",]
    );
    assert_eq!(checked.live_file_anchors, vec!["src/present_in_c2.rs"]);
    assert_eq!(checked.live_symbol_paths, vec!["src/live_first.rs"]);
    assert_eq!(
        checked.stale,
        vec![(
            "src/missing.rs".to_string(),
            AnchorKind::Path,
            "missing_path"
        )]
    );

    // Symbol with no graph anywhere -> only increments skipped_symbols_no_graph.
    let mut no_graph_counts = SweepCounts::default();
    let no_graph_res = check_row_anchors(
        &["sym_multi".to_string()],
        &[&no_graph],
        &mut no_graph_counts,
    );
    assert_eq!(no_graph_counts.skipped_symbols_no_graph, 1);
    assert_eq!(no_graph_counts.checked_anchors, 0);
    assert!(no_graph_res.stale.is_empty());

    // No-graph target + graph target that misses -> stale with missing_symbol.
    let mut mixed_counts = SweepCounts::default();
    let mixed_res = check_row_anchors(
        &["never_defined".to_string()],
        &[&no_graph, &c2],
        &mut mixed_counts,
    );
    assert_eq!(mixed_counts.checked_anchors, 1);
    assert_eq!(mixed_counts.skipped_symbols_no_graph, 0);
    assert_eq!(
        mixed_res.stale,
        vec![(
            "never_defined".to_string(),
            AnchorKind::Symbol,
            "missing_symbol"
        )]
    );

    // Two stale targets: last reason wins; reversing flips reason.
    let mut order_a_counts = SweepCounts::default();
    let order_a = check_row_anchors(
        &["sym_deleted".to_string()],
        &[&c1, &c2],
        &mut order_a_counts,
    );
    assert_eq!(
        order_a.stale,
        vec![(
            "sym_deleted".to_string(),
            AnchorKind::Symbol,
            "missing_symbol"
        )]
    );
    let mut order_b_counts = SweepCounts::default();
    let order_b = check_row_anchors(
        &["sym_deleted".to_string()],
        &[&c2, &c1],
        &mut order_b_counts,
    );
    assert_eq!(
        order_b.stale,
        vec![(
            "sym_deleted".to_string(),
            AnchorKind::Symbol,
            "symbol_file_deleted"
        )]
    );
}

#[test]
fn suggest_renames_and_build_stale_entry_propagate_focus_and_cap_suggestions() {
    let (_d1, mut c1) = empty_repo_context(true);
    let (_d2, mut c2) = empty_repo_context(true);

    add_live_file(&mut c1, "src/memory_sweep_helper.rs");
    add_symbol(
        &mut c1,
        "sweep_helper_v2_impl",
        "src/memory_sweep_helper.rs",
        12,
    );
    add_symbol(&mut c1, "sweep_helper_v2", "src/other.rs", 4);
    add_live_file(&mut c1, "src/other.rs");

    add_live_file(&mut c1, "src/dup_1.rs");
    add_live_file(&mut c1, "src/dup_2.rs");
    add_live_file(&mut c2, "src/dup_3.rs");
    add_live_file(&mut c2, "src/dup_4.rs");

    // Stale path sorting before stale symbol feeds its suggestion into focus_files, lifting
    // `sweep_helper_v2_impl` (+200 focus bonus) above `sweep_helper_v2`.
    let mut counts_path_first = SweepCounts::default();
    let res_path_first = suggest_renames(
        vec![
            (
                "src/memory_sweep.rs".to_string(),
                AnchorKind::Path,
                "missing_path",
            ),
            (
                "sweep_helper".to_string(),
                AnchorKind::Symbol,
                "missing_symbol",
            ),
        ],
        Vec::new(),
        &[],
        &[&c1],
        &mut counts_path_first,
    );
    assert_eq!(counts_path_first.stale_anchors, 2);
    assert_eq!(counts_path_first.missing_paths, 1);
    assert_eq!(counts_path_first.missing_symbols, 1);
    assert_eq!(
        res_path_first[0].suggestions,
        vec!["src/memory_sweep_helper.rs"]
    );
    assert_eq!(res_path_first[1].suggestions[0], "sweep_helper_v2_impl");

    // Reversing order: stale symbol runs before stale path, so focus_files does not yet include the path's suggestion.
    let mut counts_sym_first = SweepCounts::default();
    let res_sym_first = suggest_renames(
        vec![
            (
                "sweep_helper".to_string(),
                AnchorKind::Symbol,
                "missing_symbol",
            ),
            (
                "src/memory_sweep.rs".to_string(),
                AnchorKind::Path,
                "missing_path",
            ),
        ],
        Vec::new(),
        &[],
        &[&c1],
        &mut counts_sym_first,
    );
    assert_eq!(res_sym_first[0].suggestions[0], "sweep_helper_v2");
    assert_ne!(res_path_first[1].suggestions, res_sym_first[0].suggestions);

    // Two targets: total suggestions capped at 3 and first target's suggestions come first.
    let mut cap_counts = SweepCounts::default();
    let capped = suggest_renames(
        vec![("src/dup.rs".to_string(), AnchorKind::Path, "missing_path")],
        Vec::new(),
        &[],
        &[&c1, &c2],
        &mut cap_counts,
    );
    assert_eq!(capped[0].suggestions.len(), 3);
    assert!(
        capped[0].suggestions[0].starts_with("src/dup_1")
            || capped[0].suggestions[0].starts_with("src/dup_2")
    );

    // build_stale_entry actions.reanchor fallback and populated suggestion.
    let row = AnchoredMemoryRow {
        id: 42,
        kind: "fact".to_string(),
        scope: "proj".to_string(),
        observed_at: "2026-01-01".to_string(),
        text: "text".to_string(),
        anchors: vec!["src/unmatched_xyz_999.rs".to_string()],
    };
    let mut entry_counts = SweepCounts::default();
    let entry_no_sug = build_stale_entry(
        row,
        &["tag1".to_string()],
        RowAnchorCheck {
            stale: vec![(
                "src/unmatched_xyz_999.rs".to_string(),
                AnchorKind::Path,
                "missing_path",
            )],
            ..RowAnchorCheck::default()
        },
        &[&c1],
        &mut entry_counts,
    );
    assert_eq!(
        entry_no_sug["actions"]["reanchor"],
        "footnote memory-clean --reanchor 42 --from src/unmatched_xyz_999.rs --to <new-anchor>"
    );
}

#[test]
fn sweep_stale_anchors_multi_matches_reference_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = footnote_search::store::open(&dir.path().join("memory.db"), true).unwrap();

    // 1. Empty projects list and filtered-only project names against an uninitialized DB (no memory_anchors table).
    let (_d_empty, ctx_empty) = empty_repo_context(false);
    for case in [
        vec![],
        vec![
            ("global", &ctx_empty),
            ("personal", &ctx_empty),
            ("user", &ctx_empty),
            ("", &ctx_empty),
        ],
    ] {
        let got = sweep_stale_anchors_multi(&c, &case).unwrap();
        let want = reference_sweep_stale_anchors_multi(&c, &case).unwrap();
        assert_eq!(
            serde_json::to_string(&got).unwrap(),
            serde_json::to_string(&want).unwrap()
        );
    }

    // Golden check on the empty-projects report literal.
    let empty_got = sweep_stale_anchors_multi(&c, &[]).unwrap();
    let empty_golden = json!({
        "projects_checked": [],
        "counts": {
            "checked_memories": 0,
            "checked_anchors": 0,
            "stale_memories": 0,
            "stale_anchors": 0,
            "missing_paths": 0,
            "missing_symbols": 0,
            "skipped_symbols_no_graph": 0,
            "skipped_non_code": 0,
        },
        "stale": [],
        "changed": false,
        "how": "Nothing was changed. Pass `--root <repo>` or register a project to check code anchors.",
    });
    assert_eq!(
        serde_json::to_string(&empty_got).unwrap(),
        serde_json::to_string(&empty_golden).unwrap()
    );

    // 2. Fresh DB with no memory_anchors table and a real project.
    let (_da, mut ctx_a) = empty_repo_context(true);
    let (_db, mut ctx_b) = empty_repo_context(false);
    add_live_file(&mut ctx_a, "src/live.rs");
    add_live_file(&mut ctx_a, "src/renamed_file.rs");
    add_symbol(&mut ctx_a, "live_sym", "src/live.rs", 10);
    add_symbol(&mut ctx_a, "renamed_sym_v2", "src/renamed_file.rs", 20);
    add_live_file(&mut ctx_b, "src/b_only.rs");

    let no_table_got = sweep_stale_anchors_multi(&c, &[("alpha", &ctx_a)]).unwrap();
    let no_table_want = reference_sweep_stale_anchors_multi(&c, &[("alpha", &ctx_a)]).unwrap();
    assert_eq!(
        serde_json::to_string(&no_table_got).unwrap(),
        serde_json::to_string(&no_table_want).unwrap()
    );
    assert_eq!(no_table_got["how"], SWEEP_HOW_REMEDIATE);

    // 3. Populate memories: tagged & untagged, mixed live/stale/non-code, global, personal, other project.
    crate::remember(
        &mut c,
        &json!([
            {
                "kind": "fact",
                "scope": "alpha",
                "text": "alpha mixed anchors with tags",
                "observed_at": "2026-01-01",
                "tags": ["sweep", "rust"],
                "code": ["src/live.rs", "src/renamed.rs", "live_sym", "renamed_sym", "#86"]
            },
            {
                "kind": "fix",
                "scope": "beta",
                "text": "beta untagged memory",
                "observed_at": "2026-01-02",
                "code": ["src/b_only.rs", "src/b_missing.rs", "some_sym"]
            },
            {
                "kind": "fact",
                "scope": "global",
                "text": "global memory spanning both projects",
                "observed_at": "2026-01-03",
                "tags": ["arch"],
                "code": ["src/b_only.rs", "src/nowhere.rs", "live_sym"]
            },
            {
                "kind": "fact",
                "scope": "personal",
                "text": "personal secret memory",
                "observed_at": "2026-01-04",
                "code": ["src/secret_missing.rs"]
            },
            {
                "kind": "fact",
                "scope": "gamma",
                "text": "unrelated project memory",
                "observed_at": "2026-01-05",
                "code": ["src/gamma_missing.rs"]
            }
        ]),
        &[],
        "cli",
    )
    .unwrap();

    // Test matrix: single with graph, single without graph, two projects + global, duplicate project names.
    let (_, ctx_a_no_graph) = empty_repo_context(false);
    let cases: Vec<Vec<(&str, &RepoAnchorContext)>> = vec![
        vec![("alpha", &ctx_a)],
        vec![("alpha", &ctx_a_no_graph)],
        vec![("beta", &ctx_b), ("ALPHA", &ctx_a)],
        vec![("alpha", &ctx_a), ("alpha", &ctx_b), ("beta", &ctx_b)],
    ];
    for projects in cases {
        let got = sweep_stale_anchors_multi(&c, &projects).unwrap();
        let want = reference_sweep_stale_anchors_multi(&c, &projects).unwrap();
        assert!(
            got["stale"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["scope"] != "personal" && e["scope"] != "gamma")
        );
        assert_eq!(
            serde_json::to_string(&got).unwrap(),
            serde_json::to_string(&want).unwrap()
        );
    }
}

#[test]
fn supersede_memory_refuses_keyed_and_legacy_handoffs() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
    let legacy = crate::write::remember_in_context(
        &mut c,
        &json!([{
            "kind": "session",
            "scope": "proj",
            "observed_at": "2026-12-20",
            "text": "Legacy unkeyed handoff for proj.",
            "tags": ["handoff"]
        }]),
        &[],
        "cli",
        Some("proj"),
        None,
    )
    .unwrap();
    let legacy_id = legacy["stored"][0]["id"].as_i64().unwrap();

    let keyed = crate::write::remember_in_context(
        &mut c,
        &json!([{
            "kind": "session",
            "scope": "proj",
            "observed_at": "2026-12-21",
            "text": "Keyed handoff for thread wt-a.",
            "tags": ["handoff"]
        }]),
        &[],
        "cli",
        Some("proj"),
        Some("wt-a"),
    )
    .unwrap();
    let keyed_id = keyed["stored"][0]["id"].as_i64().unwrap();

    let stripped = crate::write::remember_in_context(
        &mut c,
        &json!([{
            "kind": "session",
            "scope": "proj",
            "observed_at": "2026-12-21",
            "text": "Keyed row whose handoff tag was stripped.",
            "tags": ["handoff"]
        }]),
        &[],
        "cli",
        Some("proj"),
        Some("wt-b"),
    )
    .unwrap();
    let stripped_id = stripped["stored"][0]["id"].as_i64().unwrap();
    c.execute(
        "DELETE FROM memory_tags WHERE source_id=(SELECT source_id FROM chunks WHERE id=?1) AND tag='handoff'",
        [stripped_id],
    )
    .unwrap();

    // Keyed, legacy unkeyed, and tag-stripped keyed rows must all be refused.
    for (label, id) in [
        ("keyed", keyed_id),
        ("legacy", legacy_id),
        ("stripped", stripped_id),
    ] {
        let err = supersede_memory(
            &mut c,
            id,
            &format!("Replacement text for {label} handoff."),
            None,
            &[],
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("handoff"),
            "{label}: unexpected error {err:#}"
        );
    }

    // All three original rows stay indexed, and keyed rows retain memory_handoff_context.
    for id in [legacy_id, keyed_id, stripped_id] {
        let status: String = c
            .query_row(
                "SELECT s.status FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "indexed", "id={id} should remain indexed");
    }
    for (id, expected) in [(keyed_id, "wt-a"), (stripped_id, "wt-b")] {
        let ctx: String = c
            .query_row(
                "SELECT h.context FROM memory_handoff_context h JOIN chunks ch ON ch.source_id=h.source_id WHERE ch.id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ctx, expected);
    }
}

#[test]
fn check_path_handles_trailing_separators_without_breaking_roots() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("crates/memory")).unwrap();
    let ctx = RepoAnchorContext::load(dir.path(), None).unwrap();

    assert!(matches!(
        ctx.check_path("crates/memory/"),
        AnchorCheck::Live { .. }
    ));
    assert!(matches!(
        ctx.check_path("crates/memory"),
        AnchorCheck::Live { .. }
    ));
    assert!(matches!(
        ctx.check_path("crates/memory\\"),
        AnchorCheck::Live { .. }
    ));
    assert!(matches!(
        ctx.check_path("crates/missing/"),
        AnchorCheck::Stale {
            reason: "missing_path"
        }
    ));
    assert!(matches!(
        ctx.check_path("/"),
        AnchorCheck::Stale {
            reason: "missing_path"
        }
    ));
    assert!(matches!(
        ctx.check_path("C:\\"),
        AnchorCheck::Stale {
            reason: "missing_path"
        }
    ));
    assert!(matches!(
        ctx.check_path("C:/"),
        AnchorCheck::Stale {
            reason: "missing_path"
        }
    ));
    assert_eq!(trim_trailing_sep("/"), "/");
    assert_eq!(trim_trailing_sep("\\"), "\\");
    assert_eq!(trim_trailing_sep("C:\\"), "C:\\");
    assert_eq!(trim_trailing_sep("C:/"), "C:/");
    assert_eq!(trim_trailing_sep("crates/memory/"), "crates/memory");
    assert_eq!(trim_trailing_sep("crates/memory\\"), "crates/memory");
}

#[test]
fn supersede_memory_preserves_existing_placeholder_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();

    for (i, placeholder) in ["<repo>", "<project>"].iter().enumerate() {
        let saved = crate::remember_in_context(
            &mut c,
            &json!([{
                "kind": "fact",
                "scope": "seed-proj",
                "observed_at": "2026-12-20",
                "text": format!("Existing row {i} stored under legacy placeholder scope.")
            }]),
            &[],
            "cli",
            None,
            None,
        )
        .unwrap();
        let old_id = saved["stored"][0]["id"].as_i64().unwrap();
        // Simulate a legacy database row already stored with `<repo>` / `<project>`.
        c.execute(
            "UPDATE memories SET scope=?1 WHERE source_id=(SELECT source_id FROM chunks WHERE id=?2)",
            rusqlite::params![placeholder, old_id],
        )
        .unwrap();

        let out = supersede_memory(
            &mut c,
            old_id,
            &format!("Replacement text {i} for existing placeholder row."),
            None,
            &[],
        )
        .unwrap_or_else(|e| panic!("supersede_memory failed on {placeholder}: {e:#}"));
        assert_eq!(out["action"], "supersede");
        assert_eq!(out["superseded"], old_id);
        assert_eq!(out["scope"], *placeholder);
        let new_id = out["created"].as_i64().unwrap();
        assert_ne!(new_id, old_id);

        let old_status: String = c
            .query_row(
                "SELECT s.status FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.id=?1",
                [old_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_status, "superseded");
    }
}
