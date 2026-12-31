//! Leakage firewall: which evaluation rows repeat training text.
//!
//! Text is normalized (lowercased, runs of whitespace made one space, ends trimmed); lengths below are bytes of that
//! form. A row leaks when, against any training row:
//! - `exact`: the two texts are equal;
//! - `window`: they share 64 consecutive bytes, at any offset on either side;
//! - `short`: the shorter one (at least `--min-short`, under 64) is in the other between word boundaries.
//!
//! Every window of the training text is indexed by a rolling hash and every match is confirmed byte for byte, so a
//! hash collision can neither invent nor hide a leak.
use crate::{Args, create, emit};
use anyhow::{Context, Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Instant;

const WINDOW: usize = 64;
const BASE: u64 = 0x0000_0100_0000_01B3;

pub struct Row {
    pub id: Value,
    pub text: String,
    line: String,
}

pub fn normalize(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    for word in lower.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// `(offset, hash)` of every `WINDOW`-byte window.
fn windows(text: &[u8]) -> impl Iterator<Item = (usize, u64)> + '_ {
    let top = BASE.wrapping_pow(WINDOW as u32 - 1);
    let first = (text.len() >= WINDOW).then(|| {
        text[..WINDOW].iter().fold(0u64, |h, &b| {
            h.wrapping_mul(BASE).wrapping_add(u64::from(b))
        })
    });
    let mut hash = first.unwrap_or(0);
    let count = first.map_or(0, |_| text.len() - WINDOW + 1);
    (0..count).map(move |i| {
        if i > 0 {
            hash = hash
                .wrapping_sub(u64::from(text[i - 1]).wrapping_mul(top))
                .wrapping_mul(BASE)
                .wrapping_add(u64::from(text[i + WINDOW - 1]));
        }
        (i, hash)
    })
}

#[derive(Clone, Copy)]
struct Loc {
    row: u32,
    pos: u32,
}
fn window_at(rows: &[Row], at: Loc) -> &[u8] {
    &rows[at.row as usize].text.as_bytes()[at.pos as usize..][..WINDOW]
}

/// The distinct windows of the training rows whose hash falls in one shard: the first place of each content.
#[derive(Default)]
struct Shard {
    first: FxHashMap<u64, Loc>,
    /// Other contents with the same hash: true collisions, nearly always none.
    collided: FxHashMap<u64, Vec<Loc>>,
}
impl Shard {
    fn build(train: &[Row], shard: u64, shards: u64) -> Self {
        let mut s = Shard::default();
        for (row, r) in train.iter().enumerate() {
            for (pos, hash) in windows(r.text.as_bytes()) {
                if shard_of(hash, shards) != shard {
                    continue;
                }
                let at = Loc {
                    row: row as u32,
                    pos: pos as u32,
                };
                let first = *s.first.entry(hash).or_insert(at);
                if window_at(train, first) != window_at(train, at) {
                    let more = s.collided.entry(hash).or_default();
                    if !more
                        .iter()
                        .any(|&m| window_at(train, m) == window_at(train, at))
                    {
                        more.push(at);
                    }
                }
            }
        }
        s
    }
    fn find(&self, train: &[Row], hash: u64, window: &[u8]) -> Option<u32> {
        let first = self.first.get(&hash)?;
        std::iter::once(first)
            .chain(self.collided.get(&hash).into_iter().flatten())
            .find(|&&at| window_at(train, at) == window)
            .map(|at| at.row)
    }
}
fn shard_of(hash: u64, shards: u64) -> u64 {
    // The high bits of a product, because the low bits of the rolling hash mix poorly.
    (hash.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) % shards
}

/// Call `found` with every needle that occurs in `hay` with a word boundary at both ends.
fn short_matches(
    needles: &FxHashMap<&str, Vec<usize>>,
    hay: &str,
    mut found: impl FnMut(&[usize]),
) {
    let mut edges = Vec::new();
    let mut in_word = false;
    for (i, c) in hay.char_indices() {
        let word = c.is_alphanumeric();
        if !(in_word && word) {
            edges.push(i);
        }
        in_word = word;
    }
    edges.push(hay.len());
    for (n, &start) in edges.iter().enumerate() {
        for &end in &edges[n + 1..] {
            if end - start >= WINDOW {
                break;
            }
            if let Some(rows) = needles.get(&hay[start..end]) {
                found(rows);
            }
        }
    }
}

fn needles(rows: &[Row], min_short: usize) -> FxHashMap<&str, Vec<usize>> {
    let mut out: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
    for (i, r) in rows.iter().enumerate() {
        if (min_short.max(1)..WINDOW).contains(&r.text.len()) {
            out.entry(&r.text).or_default().push(i);
        }
    }
    out
}

pub struct Leak {
    pub eval: usize,
    pub train: usize,
    pub rule: &'static str,
}
pub struct Audit {
    pub leaks: Vec<Leak>,
    pub windows: usize,
    pub index_ms: f64,
    pub audit_ms: f64,
}

/// Both sides must already be [`normalize`]d. Each leaking evaluation row is reported once, in row order.
pub fn audit(train: &[Row], eval: &[Row], min_short: usize, threads: usize) -> Result<Audit> {
    if train.len() > u32::MAX as usize || train.iter().any(|r| r.text.len() > u32::MAX as usize) {
        bail!("training set too large");
    }
    let threads = threads.max(1);
    let started = Instant::now();
    let shards: Vec<Shard> = std::thread::scope(|s| {
        let jobs: Vec<_> = (0..threads)
            .map(|i| s.spawn(move || Shard::build(train, i as u64, threads as u64)))
            .collect();
        jobs.into_iter()
            .map(|j| j.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    let mut exact: FxHashMap<&str, usize> = FxHashMap::default();
    for (i, r) in train.iter().enumerate() {
        if !r.text.is_empty() {
            exact.entry(&r.text).or_insert(i);
        }
    }
    let index_ms = started.elapsed().as_secs_f64() * 1e3;

    let started = Instant::now();
    let probe = |r: &Row| -> Option<(usize, &'static str)> {
        if let Some(&t) = exact.get(r.text.as_str()) {
            return Some((t, "exact"));
        }
        windows(r.text.as_bytes()).find_map(|(pos, hash)| {
            let shard = &shards[shard_of(hash, shards.len() as u64) as usize];
            let window = &r.text.as_bytes()[pos..][..WINDOW];
            shard
                .find(train, hash, window)
                .map(|t| (t as usize, "window"))
        })
    };
    let chunk = eval.len().div_ceil(threads).max(1);
    let mut hits: Vec<Option<(usize, &'static str)>> = std::thread::scope(|s| {
        let jobs: Vec<_> = eval
            .chunks(chunk)
            .map(|part| s.spawn(move || part.iter().map(probe).collect::<Vec<_>>()))
            .collect();
        jobs.into_iter()
            .flat_map(|j| j.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    // A short evaluation row inside a training row, then a short training row inside an evaluation row.
    let short_eval = needles(eval, min_short);
    if !short_eval.is_empty() {
        let mut seen = FxHashSet::default();
        for (t, r) in train.iter().enumerate() {
            short_matches(&short_eval, &r.text, |rows| {
                if seen.insert(rows[0]) {
                    for &e in rows {
                        hits[e].get_or_insert((t, "short"));
                    }
                }
            });
        }
    }
    let short_train = needles(train, min_short);
    if !short_train.is_empty() {
        for (e, r) in eval.iter().enumerate() {
            if hits[e].is_none() {
                short_matches(&short_train, &r.text, |rows| {
                    hits[e].get_or_insert((rows[0], "short"));
                });
            }
        }
    }
    Ok(Audit {
        leaks: hits
            .into_iter()
            .enumerate()
            .filter_map(|(eval, h)| h.map(|(train, rule)| Leak { eval, train, rule }))
            .collect(),
        windows: shards.iter().map(|s| s.first.len()).sum(),
        index_ms,
        audit_ms: started.elapsed().as_secs_f64() * 1e3,
    })
}

/// Append the rows of a JSONL manifest; `id` defaults to `file:line`, and `field` must be a string in every row.
pub fn read(path: &Path, field: &str, keep_line: bool, out: &mut Vec<Row>) -> Result<()> {
    let file = std::fs::File::open(path).with_context(|| path.display().to_string())?;
    for (n, line) in std::io::BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let at = || format!("{}:{}", path.display(), n + 1);
        let mut v: Value = serde_json::from_str(&line).with_context(at)?;
        let Some(text) = v[field].as_str() else {
            bail!("{}: no string field {field:?}", at());
        };
        let text = normalize(text);
        let id = match v.get_mut("id") {
            Some(id) => id.take(),
            None => Value::String(at()),
        };
        out.push(Row {
            id,
            text,
            line: if keep_line { line } else { String::new() },
        });
    }
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    let args = Args::parse(
        args,
        &[
            "train",
            "eval",
            "field",
            "min-short",
            "threads",
            "out",
            "clean",
        ],
    )?;
    let field = args.get("field").unwrap_or("text");
    let min_short = args.num("min-short", 16usize)?;
    let threads = args.num(
        "threads",
        std::thread::available_parallelism().map_or(1, |n| n.get()),
    )?;
    let started = Instant::now();
    let mut train = Vec::new();
    for path in args.all("train") {
        read(Path::new(path), field, false, &mut train)?;
    }
    let mut eval = Vec::new();
    for path in args.all("eval") {
        read(
            Path::new(path),
            field,
            args.get("clean").is_some(),
            &mut eval,
        )?;
    }
    if train.is_empty() || eval.is_empty() {
        bail!("--train and --eval each need at least one row");
    }
    let read_ms = started.elapsed().as_secs_f64() * 1e3;
    let result = audit(&train, &eval, min_short, threads)?;

    if let Some(path) = args.get("out") {
        let mut f = create(Path::new(path))?;
        for l in &result.leaks {
            let row = json!({"id": eval[l.eval].id, "rule": l.rule, "train_id": train[l.train].id});
            writeln!(f, "{row}")?;
        }
        f.flush()?;
    }
    if let Some(path) = args.get("clean") {
        let mut f = create(Path::new(path))?;
        let mut leaks = result.leaks.iter().map(|l| l.eval).peekable();
        for (i, r) in eval.iter().enumerate() {
            if leaks.next_if_eq(&i).is_none() {
                writeln!(f, "{}", r.line)?;
            }
        }
        f.flush()?;
    }
    let count = |rule: &str| result.leaks.iter().filter(|l| l.rule == rule).count();
    let seconds = started.elapsed().as_secs_f64();
    emit(
        &json!({
            "train_rows": train.len(),
            "eval_rows": eval.len(),
            "distinct_train_windows": result.windows,
            "leaked": result.leaks.len(),
            "by_rule": {"exact": count("exact"), "window": count("window"), "short": count("short")},
            "min_short": min_short,
            "threads": threads,
            "read_ms": read_ms,
            "index_ms": result.index_ms,
            "audit_ms": result.audit_ms,
            "total_ms": seconds * 1e3,
            "rows_per_s": (train.len() + eval.len()) as f64 / seconds,
        }),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(texts: &[&str]) -> Vec<Row> {
        texts
            .iter()
            .map(|t| Row {
                id: Value::Null,
                text: normalize(t),
                line: String::new(),
            })
            .collect()
    }
    fn found(train: &[&str], eval: &[&str]) -> Vec<(usize, usize, &'static str)> {
        audit(&rows(train), &rows(eval), 16, 3)
            .unwrap()
            .leaks
            .iter()
            .map(|l| (l.eval, l.train, l.rule))
            .collect()
    }

    /// `len` bytes without spaces, different for every `seed`.
    fn noise(seed: u64, len: usize) -> String {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                char::from(b'a' + (x % 26) as u8)
            })
            .collect()
    }

    #[test]
    fn every_offset_pair_of_a_64_byte_overlap_is_found_and_63_bytes_are_not() {
        let shared = noise(1, WINDOW);
        let mut found_pairs = 0;
        for eval_off in 0..16 {
            for tr_off in 0..16 {
                // Digits around the shared part, different on each side, so the overlap is exactly its length.
                let side = |off: usize, d: char, body: &str| {
                    format!(
                        "{}{body}{}",
                        d.to_string().repeat(off),
                        d.to_string().repeat(70)
                    )
                };
                let train = side(tr_off, '1', &shared);
                let eval = side(eval_off, '2', &shared);
                assert_eq!(
                    found(&[&train], &[&eval]),
                    [(0, 0, "window")],
                    "{eval_off} {tr_off}"
                );
                found_pairs += 1;
                let shorter = side(eval_off, '2', &shared[..WINDOW - 1]);
                assert_eq!(found(&[&train], &[&shorter]), [], "{eval_off} {tr_off}");
            }
        }
        assert_eq!(found_pairs, 256);
        println!("firewall offset pairs: {found_pairs}/256");
    }

    #[test]
    fn short_texts_match_whole_words_only() {
        let train = "Intro: how do I reset the index? Then more.";
        assert_eq!(
            found(&[train], &["how do I reset the index?"]),
            [(0, 0, "short")]
        );
        assert_eq!(
            found(&["how do I reset the index?"], &[train]),
            [(0, 0, "short")]
        );
        assert_eq!(found(&[train], &["do I reset the ind"]), []);
        assert_eq!(found(&[train], &["ow do I reset the index"]), []);
        assert_eq!(found(&[train], &["how do I reset the cache?"]), []);
        // Under --min-short only an equal text counts.
        assert_eq!(found(&[train], &["how do I"]), []);
        assert_eq!(found(&["Yes"], &["  YES ", "yes it is"]), [(0, 0, "exact")]);
        assert_eq!(
            found(&["é reset the whole index é"], &["reset the whole index"]),
            [(0, 0, "short")]
        );
    }

    #[test]
    fn unrelated_rows_do_not_leak() {
        let train: Vec<String> = (0..50)
            .map(|i| noise(100 + i, 40 + i as usize * 9))
            .collect();
        let eval: Vec<String> = (0..50)
            .map(|i| noise(900 + i, 20 + i as usize * 9))
            .collect();
        let t: Vec<&str> = train.iter().map(String::as_str).collect();
        let e: Vec<&str> = eval.iter().map(String::as_str).collect();
        assert_eq!(found(&t, &e), []);
    }

    #[test]
    fn manifests_round_trip_and_outputs_are_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
        let shared = noise(5, 80);
        std::fs::write(
            path("train"),
            format!("{{\"id\":\"t\",\"text\":\"{shared}\"}}\n"),
        )
        .unwrap();
        let clean = format!("{{\"id\":2,\"text\":\"{}\",\"extra\":true}}", noise(6, 80));
        std::fs::write(
            path("eval"),
            format!("{{\"id\":1,\"text\":\"X {shared}\"}}\n{clean}\n"),
        )
        .unwrap();
        let args = |out: &str| {
            [
                "--train",
                &path("train"),
                "--eval",
                &path("eval"),
                "--out",
                &path(out),
                "--clean",
                &path(&format!("{out}.clean")),
            ]
            .map(String::from)
        };
        run(&args("leaks")).unwrap();
        let leaks: Value =
            serde_json::from_str(&std::fs::read_to_string(path("leaks")).unwrap()).unwrap();
        assert_eq!(leaks, json!({"id": 1, "rule": "window", "train_id": "t"}));
        assert_eq!(
            std::fs::read_to_string(path("leaks.clean")).unwrap(),
            format!("{clean}\n")
        );
        assert!(run(&args("train")).is_err());
    }
}
