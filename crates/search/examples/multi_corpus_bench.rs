//! Benchmark of #670 (`BENCHMARKS.md` `INF-21`): single-database search, memory and a corpus searched in
//! turn, a `find`-like pass over every corpus, and the memory the process holds after `unload()`.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//!
//! `multi_corpus_bench <state-dir> <single|alternate|find> [corpus]` with `BENCH_MODELS=configured|installed` (default
//! `configured`: the models `memory.json` names first, as `footnote find` does since #670; `installed`: every installed model the
//! database has vectors from, as it did before). Reads `<state-dir>/memory.db`, `<state-dir>/corpora.json` and
//! `<state-dir>/models`, which must be a scratch copy: a search may extend a database's Tantivy folder. One JSON line per run.
use anyhow::Result;
use footnote_search::{records::Filters, semantic, store};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

const QUERIES: [&str; 20] = [
    "sqlite busy timeout",
    "hybrid score fusion",
    "python asyncio gather exceptions",
    "pandas groupby apply",
    "numpy broadcasting rules",
    "pytest fixture scope",
    "rust trait object lifetime",
    "tokio spawn blocking",
    "duckdb parquet read",
    "pydantic field validator",
    "react useEffect cleanup",
    "tailwind dark mode",
    "mypy strict optional",
    "ruff select rules",
    "polars lazy frame collect",
    "pyo3 release the gil",
    "checkpoint latency wal",
    "next.js server components",
    "recharts tooltip formatter",
    "yfinance download history",
];

fn configured(state: &Path) -> Vec<PathBuf> {
    std::fs::read(state.join("memory.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(|v| {
            v["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str().map(PathBuf::from))
                .filter(|p| p.join("manifest.json").is_file())
                .collect()
        })
        .unwrap_or_default()
}
fn installed(state: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(state.join("models"))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("manifest.json").is_file())
        .collect();
    dirs.sort();
    dirs
}
fn models_for(c: &rusqlite::Connection, state: &Path, policy: &str) -> Vec<PathBuf> {
    if policy == "configured" {
        let preferred = semantic::embedded_with(c, configured(state));
        if !preferred.is_empty() {
            return preferred;
        }
    }
    semantic::embedded_with(c, installed(state))
}

/// One search as the product does it: open the database, pick its models, search. Milliseconds and the hit count.
fn search(db: &Path, state: &Path, policy: &str, q: &str) -> Result<(f64, usize)> {
    let t = Instant::now();
    let c = store::open(db, false)?;
    let models = models_for(&c, state, policy);
    let v = semantic::search(&c, q, 5, &Filters::default(), &models)?;
    Ok((
        t.elapsed().as_secs_f64() * 1000.0,
        v["results"].as_array().map_or(0, Vec::len),
    ))
}

fn memory_mb() -> Value {
    let script = format!(
        "$p=Get-Process -Id {}; \"$($p.WorkingSet64) $($p.PrivateMemorySize64)\"",
        std::process::id()
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let mb: Vec<f64> = out
        .split_whitespace()
        .filter_map(|n| n.parse::<f64>().ok())
        .map(|b| (b / 1_048_576.0).round())
        .collect();
    json!({"working_set_mb": mb.first(), "private_mb": mb.get(1)})
}
fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}
fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len().max(1) as f64
}
fn r(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn corpus_db(state: &Path, name: &str) -> PathBuf {
    if name == "memory" {
        return state.join("memory.db");
    }
    let list: Vec<PathBuf> =
        serde_json::from_slice(&std::fs::read(state.join("corpora.json")).unwrap()).unwrap();
    list.into_iter()
        .find(|p| {
            p.parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == name)
        })
        .unwrap_or_else(|| panic!("no corpus named {name}"))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let state = PathBuf::from(&args[1]);
    let policy = std::env::var("BENCH_MODELS").unwrap_or_else(|_| "configured".into());
    let out = match args[2].as_str() {
        "single" => {
            let db = corpus_db(&state, &args[3]);
            let (cold, hits) = search(&db, &state, &policy, QUERIES[0])?;
            let mut distinct: Vec<f64> = QUERIES[1..]
                .iter()
                .map(|q| search(&db, &state, &policy, q).map(|r| r.0))
                .collect::<Result<_>>()?;
            let mut repeat: Vec<f64> = (0..20)
                .map(|_| search(&db, &state, &policy, QUERIES[0]).map(|r| r.0))
                .collect::<Result<_>>()?;
            json!({"scenario": "single", "db": args[3], "cold_ms": r(cold), "hits": hits,
                   "warm_distinct_median_ms": r(median(&mut distinct)),
                   "warm_repeat_median_ms": r(median(&mut repeat))})
        }
        "alternate" => {
            // Memory, then a corpus, 20 rounds: the one open index a process kept was evicted by every switch before #670.
            let (a, b) = (corpus_db(&state, "memory"), corpus_db(&state, &args[3]));
            let (mut ta, mut tb) = (Vec::new(), Vec::new());
            let mut first = 0.0;
            for round in 0..21 {
                let q = QUERIES[round % QUERIES.len()];
                let (x, _) = search(&a, &state, &policy, q)?;
                let (y, _) = search(&b, &state, &policy, q)?;
                if round == 0 {
                    first = x + y;
                } else {
                    ta.push(x);
                    tb.push(y);
                }
            }
            json!({"scenario": "alternate", "corpus": args[3], "first_round_ms": r(first),
                   "memory_mean_ms": r(mean(&ta)), "corpus_mean_ms": r(mean(&tb)),
                   "memory_median_ms": r(median(&mut ta)), "corpus_median_ms": r(median(&mut tb))})
        }
        "find" => {
            let list: Vec<PathBuf> =
                serde_json::from_slice(&std::fs::read(state.join("corpora.json"))?)?;
            let dbs: Vec<PathBuf> = std::iter::once(state.join("memory.db"))
                .chain(list)
                .collect();
            let pass = |q: &str| -> Result<(f64, usize)> {
                let t = Instant::now();
                let mut hits = 0;
                for db in &dbs {
                    hits += search(db, &state, &policy, q).map_or(0, |r| r.1);
                }
                Ok((t.elapsed().as_secs_f64() * 1000.0, hits))
            };
            let (cold, hits) = pass(QUERIES[0])?;
            // Same query again (what an agent retrying does) and a new one (the usual case).
            let mut repeat: Vec<f64> = (0..5)
                .map(|_| pass(QUERIES[0]).map(|r| r.0))
                .collect::<Result<_>>()?;
            let mut distinct: Vec<f64> = QUERIES[1..6]
                .iter()
                .map(|q| pass(q).map(|r| r.0))
                .collect::<Result<_>>()?;
            let before = memory_mb();
            let unloaded = semantic::unload();
            std::thread::sleep(std::time::Duration::from_secs(1));
            let after = memory_mb();
            json!({"scenario": "find", "databases": dbs.len(), "models": policy, "cold_ms": r(cold), "hits": hits,
                   "warm_repeat_median_ms": r(median(&mut repeat)), "warm_distinct_median_ms": r(median(&mut distinct)),
                   "before_unload": before, "after_unload": after, "encoders_unloaded": unloaded})
        }
        other => panic!("unknown scenario {other}"),
    };
    println!("{out}");
    Ok(())
}
