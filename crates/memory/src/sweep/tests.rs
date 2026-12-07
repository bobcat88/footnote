//! Parity and cost tests for the #436 sweep changes. The `reference_*` helpers are the code as it was
//! before the change; the new paths must return exactly what these return.

use super::*;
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
        t.is_some_and(|t| contains_identifier_token(t, "needle"))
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
