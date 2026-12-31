//! int8 nDCG@10 and a paired bootstrap, over the search engine's own quantizer and ranking.
//!
//! Fixture: `{"docs":[{"id":"d1","vector":[..]}],"queries":[{"id":"q1","vector":[..],"qrels":{"d1":1}}]}`. Gains are
//! linear (`rel / log2(rank + 1)`, as in trec_eval); score ties go to the lower document id.
use crate::{Args, emit};
use anyhow::{Context, Result, bail};
use footnote_search::semantic::Int8Corpus;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};

const DEPTH: usize = 10;

#[derive(Deserialize)]
pub struct Fixture {
    docs: Vec<Doc>,
    queries: Vec<Query>,
}
#[derive(Deserialize)]
struct Doc {
    id: String,
    vector: Vec<f32>,
}
#[derive(Deserialize)]
struct Query {
    id: String,
    vector: Vec<f32>,
    qrels: HashMap<String, f64>,
}

pub struct Scored {
    pub per_query: BTreeMap<String, f64>,
    pub norm_sq: (f64, f64),
    docs: usize,
}
impl Scored {
    pub fn mean(&self) -> f64 {
        self.per_query.values().sum::<f64>() / self.per_query.len() as f64
    }
}

fn dcg(gains: impl Iterator<Item = f64>) -> f64 {
    gains
        .take(DEPTH)
        .enumerate()
        .map(|(i, g)| g / (i as f64 + 2.0).log2())
        .sum()
}

pub fn score(mut f: Fixture) -> Result<Scored> {
    // Rows in id order, so the corpus's tie-break by row is a tie-break by id whatever order the file has.
    f.docs.sort_by(|a, b| a.id.cmp(&b.id));
    if f.docs.windows(2).any(|w| w[0].id == w[1].id) {
        bail!("duplicate document id");
    }
    let rows: Vec<&[f32]> = f.docs.iter().map(|d| d.vector.as_slice()).collect();
    let corpus = Int8Corpus::new(&rows)?;
    let mut per_query = BTreeMap::new();
    for q in &f.queries {
        let mut ideal: Vec<f64> = q.qrels.values().copied().filter(|&g| g > 0.0).collect();
        ideal.sort_by(|a, b| b.total_cmp(a));
        if ideal.is_empty() {
            bail!("query {} has no relevant document", q.id);
        }
        let got = corpus
            .top(&q.vector, DEPTH)
            .with_context(|| format!("query {}", q.id))?;
        let gains = got
            .iter()
            .map(|&(row, _)| q.qrels.get(&f.docs[row].id).map_or(0.0, |&g| g.max(0.0)));
        let ndcg = dcg(gains) / dcg(ideal.into_iter());
        if per_query.insert(q.id.clone(), ndcg).is_some() {
            bail!("duplicate query id {}", q.id);
        }
    }
    if per_query.is_empty() {
        bail!("no queries");
    }
    let norm_sq = corpus
        .norm_sq()
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &n| {
            (lo.min(n), hi.max(n))
        });
    Ok(Scored {
        per_query,
        norm_sq,
        docs: f.docs.len(),
    })
}

/// SplitMix64: a fixed, seeded stream that does not depend on any library version.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Percentile bootstrap 95% CI of the mean of the paired differences; percentiles interpolate linearly.
pub fn bootstrap_ci(diffs: &[f64], reps: usize, seed: u64) -> (f64, f64) {
    let n = diffs.len() as u64;
    let mut state = seed;
    let mut means: Vec<f64> = (0..reps)
        .map(|_| {
            let sum: f64 = (0..n)
                .map(|_| {
                    let i = (u128::from(next(&mut state)) * u128::from(n)) >> 64;
                    diffs[i as usize]
                })
                .sum();
            sum / n as f64
        })
        .collect();
    means.sort_by(f64::total_cmp);
    let at = |p: f64| {
        let x = p * (means.len() - 1) as f64;
        let (lo, hi) = (x.floor() as usize, x.ceil() as usize);
        means[lo] + (means[hi] - means[lo]) * (x - lo as f64)
    };
    (at(0.025), at(0.975))
}

fn summary(s: &Scored) -> serde_json::Value {
    json!({
        "ndcg_at_10": s.mean(),
        "queries": s.per_query.len(),
        "docs": s.docs,
        "norm_sq": {"min": s.norm_sq.0, "max": s.norm_sq.1},
        "per_query": s.per_query,
    })
}

pub fn report(
    a: &Scored,
    baseline: Option<&Scored>,
    reps: usize,
    seed: u64,
) -> Result<serde_json::Value> {
    let mut out = summary(a);
    if let Some(b) = baseline {
        if reps == 0 {
            bail!("--reps must be at least 1");
        }
        if !a.per_query.keys().eq(b.per_query.keys()) {
            bail!("the two fixtures do not have the same query ids");
        }
        let diffs: Vec<f64> = a
            .per_query
            .values()
            .zip(b.per_query.values())
            .map(|(x, y)| x - y)
            .collect();
        let (lo, hi) = bootstrap_ci(&diffs, reps, seed);
        out["baseline"] = summary(b);
        out["paired"] = json!({
            "delta": diffs.iter().sum::<f64>() / diffs.len() as f64,
            "ci95": [lo, hi],
            "replicates": reps,
            "seed": seed,
        });
    }
    Ok(out)
}

fn load(path: &str) -> Result<Scored> {
    let bytes = std::fs::read(path).with_context(|| path.to_string())?;
    score(serde_json::from_slice(&bytes).with_context(|| path.to_string())?)
}

pub fn run(args: &[String]) -> Result<()> {
    let args = Args::parse(args, &["fixture", "baseline", "seed", "reps", "out"])?;
    let a = load(args.required("fixture")?)?;
    let b = args.get("baseline").map(load).transpose()?;
    let out = report(
        &a,
        b.as_ref(),
        args.num("reps", 10_000)?,
        args.num("seed", 42)?,
    )?;
    emit(&out, args.get("out"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(angle: f32) -> Vec<f32> {
        vec![angle.cos(), angle.sin()]
    }

    fn fixture(docs: serde_json::Value, queries: serde_json::Value) -> Fixture {
        serde_json::from_value(json!({"docs": docs, "queries": queries})).unwrap()
    }

    #[test]
    fn int8_ranking_ndcg_and_norm_bounds() {
        // Given out of id order; "a" and "b" are the same vector, so the tie must go to "a".
        let f = fixture(
            json!([
                {"id": "c", "vector": unit(1.5)},
                {"id": "b", "vector": unit(0.0)},
                {"id": "a", "vector": unit(0.0)},
            ]),
            json!([{"id": "q", "vector": unit(0.1), "qrels": {"b": 1}}]),
        );
        let s = score(f).unwrap();
        assert!((s.mean() - 1.0 / 3f64.log2()).abs() < 1e-12);
        assert!(s.norm_sq.0 >= 0.95 * 0.95 && s.norm_sq.1 <= 1.05 * 1.05);
    }

    #[test]
    fn graded_gains_are_linear() {
        let f = fixture(
            json!([{"id": "a", "vector": unit(0.0)}, {"id": "b", "vector": unit(1.0)}]),
            json!([{"id": "q", "vector": unit(0.0), "qrels": {"a": 1, "b": 3}}]),
        );
        let second = 1.0 / 3f64.log2();
        let want = (1.0 + 3.0 * second) / (3.0 + second);
        assert!((score(f).unwrap().mean() - want).abs() < 1e-12);
    }

    #[test]
    fn a_damaged_vector_is_refused() {
        for bad in [vec![2.0, 0.0], vec![0.0, 0.0], vec![0.5, 0.0]] {
            assert!(Int8Corpus::new(&[bad]).is_err());
        }
        let corpus = Int8Corpus::new(&[unit(0.0)]).unwrap();
        assert!(corpus.top(&[1.0], 1).is_err());
    }

    #[test]
    fn paired_bootstrap_is_bit_identical_for_a_seed() {
        let diffs: Vec<f64> = (0..200).map(|i| f64::from(i % 7) / 10.0 - 0.2).collect();
        let a = bootstrap_ci(&diffs, 10_000, 7);
        let b = bootstrap_ci(&diffs, 10_000, 7);
        assert_eq!(
            (a.0.to_bits(), a.1.to_bits()),
            (b.0.to_bits(), b.1.to_bits())
        );
        assert_ne!(a, bootstrap_ci(&diffs, 10_000, 8));
        let mean = diffs.iter().sum::<f64>() / diffs.len() as f64;
        assert!(a.0 < mean && mean < a.1);
        assert_eq!(bootstrap_ci(&[0.25; 9], 100, 1), (0.25, 0.25));
    }
}
