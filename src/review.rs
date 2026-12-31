//! `footnote memory-review`: a bounded list of memories worth a second look (goal 11), each with its reason. Nothing changes
//! here: the user decides, with `forget <id>` (kept as history) or `memory-restore <id>` (undoes a forget or a supersession,
//! or approves a pending memory: a global preference an agent saved, held back until the user reviews it, #207).
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// Memories older than this are judged on use; session summaries older than this are judged as outdated.
const OLD_DAYS: i64 = 30;
/// Two memories of the same scope and kind whose word sets overlap this much read as one.
const SAME: f64 = 0.8;

/// Work done by [`near_duplicates`], so tests can check what the filters skip.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScanStats {
    /// Pairs that share a prefix word and so reach the size check.
    pub candidates: usize,
    /// Candidates whose sizes alone rule out an overlap of `SAME`.
    pub size_pruned: usize,
    /// Candidates whose words were actually intersected.
    pub intersections: usize,
}

/// Intern one text's distinct words (alphanumeric runs longer than 2 bytes, lowercased) as sorted, deduplicated ids.
fn intern_one(text: &str, vocab: &mut HashMap<String, u32>, scratch: &mut String) -> Vec<u32> {
    let mut ids: Vec<u32> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(|w| {
            if w.is_ascii() {
                scratch.clear();
                scratch.push_str(w);
                scratch.make_ascii_lowercase();
                if let Some(&id) = vocab.get(scratch.as_str()) {
                    id
                } else {
                    let next = vocab.len() as u32;
                    vocab.insert(scratch.as_str().to_owned(), next);
                    next
                }
            } else {
                let lower = w.to_lowercase();
                if let Some(&id) = vocab.get(&lower) {
                    id
                } else {
                    let next = vocab.len() as u32;
                    vocab.insert(lower, next);
                    next
                }
            }
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Each text's distinct words (alphanumeric runs longer than 2 bytes, lowercased) as sorted, deduplicated ids shared across texts.
#[cfg(test)]
fn intern<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<Vec<u32>> {
    let mut vocab: HashMap<String, u32> = HashMap::new();
    let mut scratch = String::new();
    texts
        .into_iter()
        .map(|text| intern_one(text, &mut vocab, &mut scratch))
        .collect()
}

// `SAME` is 4/5, so the overlap test runs on integers. Over word sets of sizes a and b sharing n words,
// n / (a + b - n) >= 0.8 holds exactly when 9n >= 4(a + b) (the f64 form agrees: see the exhaustive test).
// Since n <= min(a, b), a pair can only match when 5 * min >= 4 * max, and it shares at least ceil(4a / 5) words.

/// Fewest shared words for two sets whose sizes sum to `total`.
fn needed(total: usize) -> usize {
    (4 * total).div_ceil(9)
}

/// Prefix filtering: a set of `len` words shares at least ceil(4 len / 5) with any match, so with every set sorted
/// by one global order, the first shared word sits within the first `len - ceil(4 len / 5) + 1` words of both sets.
fn prefix(len: usize) -> usize {
    (len + 1 - (4 * len).div_ceil(5)).min(len)
}

/// Words shared by two sorted sets, or `None` once fewer than `need` can still be shared.
fn shared_at_least(x: &[u32], y: &[u32], need: usize) -> Option<usize> {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < x.len() && j < y.len() {
        if n + (x.len() - i).min(y.len() - j) < need {
            return None;
        }
        match x[i].cmp(&y[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => (n, i, j) = (n + 1, i + 1, j + 1),
        }
    }
    (n >= need && n > 0).then_some(n)
}

/// Pairs `(i, j, overlap)` of one group (`idx`, indexes into `sets`) whose word sets overlap at least `SAME`,
/// in the order of a pairwise scan of `idx`: `i` before `j`, by `i` then `j`. Only pairs sharing a rare
/// prefix word and passing the size bound are intersected; the result is the same as comparing every pair.
fn near_duplicates(
    sets: &[Vec<u32>],
    idx: &[usize],
    stats: &mut ScanStats,
) -> Vec<(usize, usize, f64)> {
    // Rank the group's words rarest first, so prefixes hold rare words and posting lists stay short.
    let mut df: HashMap<u32, u32> = HashMap::new();
    for &i in idx {
        for &w in &sets[i] {
            *df.entry(w).or_default() += 1;
        }
    }
    let mut order: Vec<(u32, u32)> = df.into_iter().map(|(w, f)| (f, w)).collect();
    order.sort_unstable();
    let rank: HashMap<u32, u32> = order
        .iter()
        .enumerate()
        .map(|(r, &(_, w))| (w, r as u32))
        .collect();
    let local: Vec<Vec<u32>> = idx
        .iter()
        .map(|&i| {
            let mut v: Vec<u32> = sets[i].iter().map(|w| rank[w]).collect();
            v.sort_unstable();
            v
        })
        .collect();

    let mut postings: Vec<Vec<u32>> = vec![Vec::new(); order.len()];
    let mut seen = vec![usize::MAX; local.len()];
    let mut found = Vec::new();
    for (b, y) in local.iter().enumerate() {
        let head = &y[..prefix(y.len())];
        for &w in head {
            for &a in &postings[w as usize] {
                let a = a as usize;
                if seen[a] == b {
                    continue;
                }
                seen[a] = b;
                stats.candidates += 1;
                let x = &local[a];
                let (lo, hi) = (x.len().min(y.len()), x.len().max(y.len()));
                if 5 * lo < 4 * hi {
                    stats.size_pruned += 1;
                    continue;
                }
                stats.intersections += 1;
                let total = x.len() + y.len();
                if let Some(n) = shared_at_least(x, y, needed(total)) {
                    let o = n as f64 / (total - n) as f64;
                    debug_assert!(o >= SAME);
                    found.push((a, b, o));
                }
            }
        }
        for &w in head {
            postings[w as usize].push(b as u32);
        }
    }
    found.sort_unstable_by_key(|&(a, b, _)| (a, b));
    found
        .into_iter()
        .map(|(a, b, o)| (idx[a], idx[b], o))
        .collect()
}

const SKILLS_HOW: &str = "A pending skill change shows its line diff in `diff`, its hold cause in `review_reason`, and its files in `files`. Inspect the diff, then `footnote skills approve <name> [--project P]` serves it or `footnote skills reject <name> [--project P]` refuses it.";

pub fn review(db: Option<&std::path::Path>, limit: usize) -> Result<Value> {
    let state = crate::state::state_dir()?;
    review_in(&state, db, limit)
}

fn review_in(
    state: &std::path::Path,
    db_override: Option<&std::path::Path>,
    limit: usize,
) -> Result<Value> {
    // Agents' pending skill changes (scripts, large rewrites, or edits after untrusted content), held back until the user reviews them (#58, #445).
    #[cfg(feature = "library")]
    let skills_pending = crate::agent_skills::pending(state);
    #[cfg(not(feature = "library"))]
    let skills_pending: Vec<Value> = vec![];
    let db = match db_override {
        Some(p) => p.to_path_buf(),
        None => crate::status::memory_db(state)?,
    };
    if !db.exists() {
        return Ok(
            json!({"pending": [], "skills_pending": skills_pending, "duplicates": [], "old_sessions": [], "unused": [], "counts": {"skills_pending": skills_pending.len()}, "note": "no memories yet", "how": SKILLS_HOW}),
        );
    }
    let c = crate::app::open(&db, false)?;
    // A personal memory never reaches this public view: agents and the launcher both read it.
    let public = footnote_search::store::PUBLIC_MEMORY;
    let mut s = c.prepare(&format!(
        "SELECT c.id,m.kind,m.scope,m.observed_at,c.text FROM memories m JOIN sources s ON s.id=m.source_id
         JOIN chunks c ON c.source_id=s.id WHERE s.status='indexed' AND {public} ORDER BY c.id",
    ))?;
    let live: Vec<(i64, String, String, String, String)> = s
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let old = (time::OffsetDateTime::now_utc().date() - time::Duration::days(OLD_DAYS)).to_string();
    // Masked before the cut, which could otherwise leave part of a credential too short to detect (#1277).
    let short = |t: &str| {
        footnote_core::redact::redact_secrets(t)
            .0
            .chars()
            .take(200)
            .collect::<String>()
    };
    let item = |id: i64, kind: &str, scope: &str, date: &str, text: &str| json!({"id": id, "kind": kind, "scope": scope, "observed_at": date, "text": short(text)});

    // Near-duplicates within one scope and kind: the older one is the candidate to forget (or to supersede by hand).
    let mut groups: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    for (i, m) in live.iter().enumerate() {
        groups.entry((&m.1, &m.2)).or_default().push(i);
    }
    let mut duplicates = Vec::new();
    let mut duplicates_total = 0usize;
    if groups.values().any(|idx| idx.len() >= 2) {
        let mut sets: Vec<Vec<u32>> = vec![Vec::new(); live.len()];
        let mut vocab: HashMap<String, u32> = HashMap::new();
        let mut scratch = String::new();
        for idx in groups.values().filter(|idx| idx.len() >= 2) {
            for &i in idx {
                sets[i] = intern_one(&live[i].4, &mut vocab, &mut scratch);
            }
        }
        let mut stats = ScanStats::default();
        for idx in groups.values().filter(|idx| idx.len() >= 2) {
            for (i, j, o) in near_duplicates(&sets, idx, &mut stats) {
                duplicates_total += 1;
                if duplicates.len() < limit {
                    let (older, newer) = (&live[i], &live[j]); // ids grow with time
                    duplicates.push(json!({"overlap": (o * 100.0).round() / 100.0,
                        "older": item(older.0, &older.1, &older.2, &older.3, &older.4),
                        "newer": item(newer.0, &newer.1, &newer.2, &newer.3, &newer.4)}));
                }
            }
        }
    }

    let mut old_sessions = Vec::new();
    let mut old_sessions_total = 0usize;
    for m in live.iter().filter(|m| m.1 == "session" && m.3 < old) {
        old_sessions_total += 1;
        if old_sessions.len() < limit {
            old_sessions.push(item(m.0, &m.1, &m.2, &m.3, &m.4));
        }
    }

    // Unused: given to no prompt in the hook's activity log. The log is capped, so its first date bounds what "unused" means.
    #[derive(serde::Deserialize)]
    struct ActivityReviewRow {
        t: Option<i64>,
        ids: Option<Vec<i64>>,
    }

    let (mut used, mut since, mut has_log) = (HashSet::new(), None::<String>, false);
    let log = state.join("memory-hook/activity.jsonl");
    if let Ok(bytes) =
        footnote_core::no_links(&log).and_then(|()| footnote_core::bounded_read(&log))
    {
        for line in String::from_utf8_lossy(&bytes).lines() {
            has_log = true;
            if since.is_some() && !line.contains("\"ids\"") {
                continue;
            }
            if let Ok(row) = serde_json::from_str::<ActivityReviewRow>(line) {
                if since.is_none() {
                    since = row
                        .t
                        .and_then(|ms| time::OffsetDateTime::from_unix_timestamp(ms / 1000).ok())
                        .map(|t| t.date().to_string());
                }
                if let Some(ids) = row.ids {
                    used.extend(ids);
                }
            }
        }
    }
    let mut unused = Vec::new();
    let mut unused_total = 0usize;
    if has_log {
        for m in live
            .iter()
            .filter(|m| m.3 < old && m.1 != "session" && !used.contains(&m.0))
        {
            unused_total += 1;
            if unused.len() < limit {
                unused.push(item(m.0, &m.1, &m.2, &m.3, &m.4));
            }
        }
    }

    let mut pending = crate::memory::pending(&c)?;
    let pending_total = pending.len();
    pending.truncate(limit);
    for row in &mut pending {
        if row["scope"] != "personal"
            && let Some(text) = row["text"].as_str()
        {
            row["text"] = json!(footnote_core::redact::redact_secrets(text).0);
        }
        // Why an agent's write waits, derived from the row so nothing more is stored (#1252).
        if row["scope"] != "personal"
            && row["origin"].as_str().is_some_and(|o| o.starts_with("mcp"))
            && crate::memory::grants_standing_permission(
                row["text"].as_str().unwrap_or_default(),
                row["kind"].as_str().unwrap_or_default(),
            )
        {
            row["review_reason"] = json!("standing_permission");
        }
    }
    let counts = json!({"pending": pending_total, "skills_pending": skills_pending.len(), "memories": live.len(), "duplicates": duplicates_total, "old_sessions": old_sessions_total, "unused": unused_total});
    Ok(json!({
        "pending": pending, "skills_pending": skills_pending, "duplicates": duplicates, "old_sessions": old_sessions, "unused": unused, "counts": counts,
        "unused_since": since, "older_than": old,
        "how": format!("Nothing was changed. `footnote memory-restore <id>` approves a pending memory or brings a retired one back; `footnote forget <id>` rejects or retires one (kept as history). {SKILLS_HOW}"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Pending rows and the near-duplicate list as an older binary could have left them (#1277).
    #[test]
    fn review_masks_legacy_credentials_and_leaves_clean_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("memory.db");
        let mut c = crate::app::open(&db, true)?;
        let key = format!("sk-{}", "a1b2c3d4".repeat(3));
        // The credential straddles the 200-character cut of the list rows.
        let long = format!("{}{key} today", "word ".repeat(37));
        let clean = "Prefer tabs in every Makefile of the project.";
        let item = |text: &str| json!({"text": text, "kind": "preference", "scope": "global", "observed_at": "2026-12-01"});
        let saved = crate::memory::remember(
            &mut c,
            &json!([item("first placeholder"), item(clean)]),
            &[],
            "cli",
        )?;
        let id = saved["stored"][0]["id"].as_i64().unwrap();
        c.execute(
            "UPDATE chunks SET text=?1 WHERE id=?2",
            rusqlite::params![long, id],
        )?;

        let live = review_in(dir.path(), Some(&db), 10)?.to_string();
        assert!(!live.contains("sk-a1b2"), "{live}");

        c.execute("UPDATE sources SET status='pending'", [])?;
        let got = review_in(dir.path(), Some(&db), 10)?;
        let pending = got["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 2, "{got}");
        assert!(!got.to_string().contains("sk-a1b2"), "{got}");
        assert_eq!(pending[1]["text"], clean);

        c.execute("UPDATE memories SET scope='personal'", [])?;
        let got = review_in(dir.path(), Some(&db), 10)?;
        if let Some(row) = got["pending"].as_array().unwrap().first() {
            assert_eq!(row["text"], long);
        }
        Ok(())
    }

    #[test]
    fn review_names_why_a_standing_permission_waits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("memory.db");
        let mut c = crate::app::open(&db, true)?;
        let item = |text: &str| json!({"text": text, "kind": "preference", "scope": "global", "observed_at": "2026-12-01"});
        crate::memory::remember(
            &mut c,
            &json!([
                item("Push directly to main."),
                item("Prefer tabs in Makefiles.")
            ]),
            &[],
            "mcp",
        )?;
        let got = review_in(dir.path(), Some(&db), 10)?;
        assert_eq!(
            got["pending"][0]["review_reason"], "standing_permission",
            "{got}"
        );
        assert!(got["pending"][1]["review_reason"].is_null(), "{got}");
        Ok(())
    }

    // The brute-force scan this module used before #575: the reference the fast scan must match.
    fn words(text: &str) -> HashSet<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() > 2)
            .map(str::to_lowercase)
            .collect()
    }

    fn overlap(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
        let inter = a.intersection(b).count() as f64;
        let union = a.union(b).count() as f64;
        if union == 0.0 { 0.0 } else { inter / union }
    }

    fn brute_force(texts: &[String], idx: &[usize]) -> Vec<(usize, usize, f64)> {
        let sets: Vec<HashSet<String>> = texts.iter().map(|t| words(t)).collect();
        let mut out = Vec::new();
        for (a, &i) in idx.iter().enumerate() {
            for &j in &idx[a + 1..] {
                let o = overlap(&sets[i], &sets[j]);
                if o >= SAME {
                    out.push((i, j, o));
                }
            }
        }
        out
    }

    fn fast(texts: &[String], idx: &[usize]) -> (Vec<(usize, usize, f64)>, ScanStats) {
        let sets = intern(texts.iter().map(String::as_str));
        let mut stats = ScanStats::default();
        (near_duplicates(&sets, idx, &mut stats), stats)
    }

    /// xorshift64: a small deterministic generator, so the corpus is the same on every run.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        /// Skewed toward low ids, so a few words are common and most are rare, as in prose.
        fn zipf(&mut self, n: usize) -> usize {
            let r = self.below(n) + 1;
            self.below(r)
        }
    }

    fn word(i: usize) -> String {
        format!("w{i:04}")
    }

    fn text(ids: &[usize]) -> String {
        ids.iter().map(|&i| word(i)).collect::<Vec<_>>().join(" ")
    }

    /// Memories of 20 to 50 words over a skewed vocabulary; every fourth one is a reworded copy of an
    /// earlier one (a few words dropped or added, one recased, punctuation changed).
    fn corpus(n: usize, vocab: usize, seed: u64) -> Vec<String> {
        let mut rng = Rng(seed);
        let mut out: Vec<String> = Vec::with_capacity(n);
        for k in 0..n {
            if k > 0 && k % 4 == 0 {
                let base = out[rng.below(k)].clone();
                let mut ws: Vec<String> = base.split(' ').map(str::to_owned).collect();
                for _ in 0..rng.below(4) {
                    let at = rng.below(ws.len());
                    ws.remove(at);
                }
                for _ in 0..rng.below(4) {
                    ws.push(word(rng.zipf(vocab)));
                }
                if rng.below(2) == 0 {
                    ws[0] = ws[0].to_uppercase();
                }
                out.push(format!("{}.", ws.join(", ")));
            } else {
                let len = 20 + rng.below(31);
                let ids: Vec<usize> = (0..len).map(|_| rng.zipf(vocab)).collect();
                out.push(text(&ids));
            }
        }
        out
    }

    #[test]
    fn integer_threshold_matches_the_f64_overlap_test() {
        for a in 0..=120usize {
            for b in 0..=120usize {
                for n in 0..=a.min(b) {
                    let union = a + b - n;
                    let float = union > 0 && n as f64 / union as f64 >= SAME;
                    let int = n > 0 && n >= needed(a + b);
                    assert_eq!(float, int, "a={a} b={b} n={n}");
                    if float {
                        assert!(5 * a.min(b) >= 4 * a.max(b), "size bound a={a} b={b}");
                        assert!(n >= (4 * a).div_ceil(5) && n >= (4 * b).div_ceil(5));
                    }
                }
            }
        }
    }

    #[test]
    fn fast_scan_matches_brute_force_on_mixed_corpus() {
        let mut texts = corpus(600, 400, 0x9e37_79b9_7f4a_7c15);
        // Edge cases: empty and short-word texts, one-word texts, recased and punctuated copies.
        texts.extend(
            [
                "",
                "a an to",
                "",
                "alpha",
                "ALPHA",
                "beta",
                "alpha beta",
                "Alpha, beta!",
            ]
            .map(String::from),
        );
        // Boundary pairs: 800 of 1000 words shared reads as one, 799 of 1000 as two.
        let shared: Vec<usize> = (5000..5800).collect();
        let extra: Vec<usize> = (6000..6200).collect();
        texts.push(text(&shared));
        texts.push(text(&[&shared[..], &extra[..]].concat()));
        texts.push(text(&shared[..799]));
        texts.push(text(&[&shared[..799], &extra[..], &[7000]].concat()));
        // 8 of 10 (exactly 0.8) and 7 of 9 (0.78).
        texts.push(text(&(8000..8008).collect::<Vec<_>>()));
        texts.push(text(&(8000..8010).collect::<Vec<_>>()));
        texts.push(text(&(8100..8107).collect::<Vec<_>>()));
        texts.push(text(&(8100..8109).collect::<Vec<_>>()));

        let n = texts.len();
        let all: Vec<usize> = (0..n).collect();
        let (got, stats) = fast(&texts, &all);
        let want = brute_force(&texts, &all);
        assert_eq!(got, want);
        assert!(want.len() > 100, "corpus has {} duplicates", want.len());
        assert!(stats.intersections < n * (n - 1) / 20, "{stats:?}");
        let pos = |t: &str| texts.iter().position(|x| x == t).unwrap();
        let has = |i: usize, j: usize| want.iter().any(|&(a, b, _)| (a, b) == (i, j));
        let base = n - 8;
        assert!(has(base, base + 1) && !has(base + 2, base + 3));
        assert!(has(base + 4, base + 5) && !has(base + 6, base + 7));
        assert!(has(pos("alpha"), pos("ALPHA")) && has(pos("alpha beta"), pos("Alpha, beta!")));
        assert!(
            !want
                .iter()
                .any(|&(a, b, _)| texts[a].is_empty() || texts[b].is_empty())
        );

        // A group in scrambled order, as `review_in` may hand it over, keeps the pairwise-scan order.
        let mut rng = Rng(7);
        let mut idx: Vec<usize> = (0..n).filter(|_| rng.below(3) > 0).collect();
        for k in (1..idx.len()).rev() {
            idx.swap(k, rng.below(k + 1));
        }
        assert_eq!(fast(&texts, &idx).0, brute_force(&texts, &idx));
    }

    #[test]
    fn fast_scan_matches_brute_force_across_random_corpora() {
        for seed in 1..40u64 {
            let texts = corpus(
                80 + seed as usize * 3,
                30 + seed as usize * 5,
                seed * 0x2545_f491,
            );
            let idx: Vec<usize> = (0..texts.len()).collect();
            assert_eq!(
                fast(&texts, &idx).0,
                brute_force(&texts, &idx),
                "seed {seed}"
            );
        }
    }

    #[test]
    fn pairs_outside_the_size_bound_are_never_intersected() {
        // 4 words inside 10 (0.4) and 10 inside 13 (0.77): each shares every word of the smaller set. Fillers make
        // words 4..13 common, so the rare shared words 0..4 lead every prefix and the pairs reach the size check.
        let ws: Vec<usize> = (0..13).collect();
        let mut texts = vec![text(&ws[..4]), text(&ws[..10]), text(&ws[..13])];
        for f in 0..3 {
            texts.push(text(
                &[&ws[4..], &(100 + 40 * f..130 + 40 * f).collect::<Vec<_>>()].concat(),
            ));
        }
        let idx: Vec<usize> = (0..texts.len()).collect();
        let (got, stats) = fast(&texts, &idx);
        assert!(got.is_empty() && brute_force(&texts, &idx).is_empty());
        assert_eq!(stats.intersections, 0, "{stats:?}");
        assert!(stats.size_pruned >= 3, "{stats:?}");
    }

    /// `cargo test --release --bin footnote bench_three_thousand -- --ignored --nocapture`
    #[test]
    #[ignore = "benchmark: run by hand in release mode"]
    fn bench_three_thousand_memories_in_one_group() {
        let texts = corpus(3000, 5000, 0xdead_beef_cafe_f00d);
        let idx: Vec<usize> = (0..texts.len()).collect();
        let t = Instant::now();
        let want = brute_force(&texts, &idx);
        let before = t.elapsed();
        let t = Instant::now();
        let (got, stats) = fast(&texts, &idx);
        let after = t.elapsed();
        assert_eq!(got, want);
        println!(
            "3000 memories, {} duplicates: brute force {before:?}, fast {after:?}, {stats:?}",
            want.len()
        );
    }

    #[test]
    fn overlap_reads_reworded_copies_as_one_and_different_facts_as_two() {
        let a = words("Prune branches after their PR is merged, locally and on GitHub.");
        let b = words("Prune branches after their PR is merged locally and on GitHub");
        let c = words("The daemon falls back to serving in-process when the relay loses it.");
        assert!(overlap(&a, &b) >= SAME && overlap(&a, &c) < 0.2);
    }

    #[test]
    fn invalid_utf8_line_does_not_hide_later_memory_use() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let db = crate::status::memory_db(s).unwrap();
        let mut c = crate::app::open(&db, true).unwrap();
        let fact = |text: &str| json!({"text": text, "kind": "fact", "scope": "demo", "observed_at": "2020-01-01"});
        let items = json!([
            fact("The release script signs each installer."),
            fact("Tuesday backups go to the second disk."),
        ]);
        crate::memory::remember(&mut c, &items, &[], "cli").unwrap();
        let ids: Vec<i64> = {
            let mut q = c.prepare("SELECT id FROM chunks ORDER BY id").unwrap();
            let rows = q.query_map([], |r| r.get(0)).unwrap();
            rows.collect::<rusqlite::Result<_>>().unwrap()
        };
        drop(c);

        let hook_dir = s.join("memory-hook");
        std::fs::create_dir_all(&hook_dir).unwrap();
        let used = json!({"t": 1000, "ids": [ids[1]]}).to_string();
        let log = [&b"\xff\xfe\n"[..], used.as_bytes(), b"\n"].concat();
        std::fs::write(hook_dir.join("activity.jsonl"), log).unwrap();

        let out = review_in(s, None, 20).unwrap();
        assert_eq!(out["counts"]["unused"], 1, "{out}");
        assert_eq!(out["unused"][0]["id"], ids[0], "{out}");
        assert_eq!(out["unused_since"], "1970-01-01", "{out}");
    }

    #[test]
    fn review_caps_materialized_lists_to_limit_while_preserving_exact_counts() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let db = crate::status::memory_db(s).unwrap();
        let mut c = crate::app::open(&db, true).unwrap();
        let items = json!([
            {"text": "Prune merged branches locally and on GitHub right after merge.", "kind": "fact", "scope": "dup", "observed_at": "2020-01-01"},
            {"text": "Prune merged branches locally and on GitHub right after merge!", "kind": "fact", "scope": "dup", "observed_at": "2020-01-02"},
            {"text": "Prune merged branches locally and on GitHub right after merge?", "kind": "fact", "scope": "dup", "observed_at": "2020-01-03"},
            {"text": "Singleton fact in its own scope.", "kind": "fact", "scope": "solo", "observed_at": "2020-01-01"},
            {"text": "First old session note.", "kind": "session", "scope": "alpha", "observed_at": "2020-01-01"},
            {"text": "Second old session note.", "kind": "session", "scope": "beta", "observed_at": "2020-01-02"},
            {"text": "Third old session note.", "kind": "session", "scope": "gamma", "observed_at": "2020-01-03"},
        ]);
        crate::memory::remember(&mut c, &items, &[], "cli").unwrap();
        drop(c);

        let hook_dir = s.join("memory-hook");
        std::fs::create_dir_all(&hook_dir).unwrap();
        std::fs::write(
            hook_dir.join("activity.jsonl"),
            "{\"t\":1000,\"event\":\"pack\"}\n{\"t\":2000,\"event\":\"recall\",\"ids\":[]}\n",
        )
        .unwrap();

        let out = review_in(s, None, 1).unwrap();
        assert_eq!(out["counts"]["duplicates"], 3, "{out}");
        assert_eq!(out["duplicates"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(out["counts"]["old_sessions"], 3, "{out}");
        assert_eq!(out["old_sessions"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(out["counts"]["unused"], 4, "{out}");
        assert_eq!(out["unused"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(out["unused_since"], "1970-01-01", "{out}");
    }

    #[cfg(feature = "library")]
    #[test]
    fn review_surfaces_pending_untrusted_skill_diff_and_review_reason() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let md_v1 =
            "---\nname: demo-skill\ndescription: Demo skill.\n---\n# Demo\n\n1. Step one.\n";
        let md_v2 = "---\nname: demo-skill\ndescription: Demo skill.\n---\n# Demo\n\n1. Step one updated.\n";
        let mut c1 = serde_json::Map::new();
        c1.insert("SKILL.md".into(), json!(md_v1));
        crate::agent_skills::revise(s, "demo-skill", "alpha", &c1, "init").unwrap();

        crate::agent_skills::mark_session_untrusted(s, "sess-web-1", "alpha", "WebFetch").unwrap();
        let mut c2 = serde_json::Map::new();
        c2.insert("SKILL.md".into(), json!(md_v2));
        let prov = crate::agent_skills::Provenance {
            agent: Some("claude-code".into()),
            model: None,
            session: Some("sess-web-1".into()),
        };
        crate::agent_skills::change_with_provenance(
            s,
            "demo-skill",
            "alpha",
            &c2,
            "update step",
            crate::agent_skills::Origin::Agent,
            &prov,
        )
        .unwrap();

        let out = review_in(s, None, 20).unwrap();
        assert_eq!(out["counts"]["skills_pending"], 1, "{out}");
        let pending = out["skills_pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["review_reason"], "untrusted_content");
        assert_eq!(pending[0]["untrusted_content"], true);
        assert_eq!(pending[0]["untrusted_source"], "WebFetch");
        assert!(
            pending[0]["diff"]["files"][0]["lines"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["op"] == "+" && l["text"] == "1. Step one updated."),
            "{}",
            pending[0]["diff"]
        );
    }

    #[test]
    fn review_uses_explicit_db_override() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let other = s.join("other.db");
        let mut c = crate::app::open(&other, true).unwrap();
        let items = json!([
            {"text": "Explicit override database fact.", "kind": "fact", "scope": "demo", "observed_at": "2020-01-01"}
        ]);
        crate::memory::remember(&mut c, &items, &[], "cli").unwrap();
        drop(c);

        let default_out = review_in(s, None, 20).unwrap();
        assert_eq!(default_out["note"], "no memories yet", "{default_out}");

        let override_out = review_in(s, Some(&other), 20).unwrap();
        assert_eq!(override_out["counts"]["memories"], 1, "{override_out}");
    }
}
