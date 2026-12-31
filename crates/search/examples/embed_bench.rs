//! Offline embedding lab for CPU benchmarks and dataset audits (#1270). Nothing here ships in the `footnote` binary.
//!
//! `cargo run --release -p footnote-search --example embed_bench -- <subcommand> [options]`
//!
//! - `score --fixture a.json [--baseline b.json] [--seed N] [--reps N] [--out report.json]`: int8 nDCG@10 through the
//!   search engine's own quantizer, validator, scorer and ranking, plus a paired bootstrap 95% CI of `a - b`.
//! - `bench --model <dir> [--fixture cpu_fixture.json] [--queries N>=1000] [--threads N] [--bulk-reps N] [--out f]`:
//!   CPU latency and bulk throughput of the shipped `Encoder`.
//! - `firewall --train t.jsonl [--train u.jsonl] --eval e.jsonl [--field text] [--min-short 16] [--threads N]
//!   [--out leaks.jsonl] [--clean clean.jsonl]`: flag evaluation rows that repeat training text.
//!
//! Output files are never overwritten. Without a subcommand, a `--features llama` build runs the GGUF throughput
//! bench of `embed_bench/gguf.rs` (#629).
//!
//! Tests: `cargo test -p footnote-search --example embed_bench`.
#[path = "embed_bench/bench.rs"]
mod bench;
#[path = "embed_bench/firewall.rs"]
mod firewall;
#[cfg(feature = "llama")]
#[path = "embed_bench/gguf.rs"]
mod gguf;
#[path = "embed_bench/score.rs"]
mod score;

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::Path;

/// `--name value` pairs; a repeated name keeps every value.
pub(crate) struct Args(Vec<(String, String)>);
impl Args {
    pub(crate) fn parse(args: &[String], known: &[&str]) -> Result<Self> {
        let mut out = Vec::new();
        let mut it = args.iter();
        while let Some(name) = it.next() {
            let Some(key) = name.strip_prefix("--").filter(|k| known.contains(k)) else {
                bail!("unknown option {name}");
            };
            let value = it.next().with_context(|| format!("{name} needs a value"))?;
            out.push((key.to_string(), value.clone()));
        }
        Ok(Self(out))
    }
    pub(crate) fn all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    pub(crate) fn get<'a>(&'a self, key: &'a str) -> Option<&'a str> {
        self.all(key).last()
    }
    pub(crate) fn required<'a>(&'a self, key: &'a str) -> Result<&'a str> {
        self.get(key)
            .with_context(|| format!("--{key} is required"))
    }
    pub(crate) fn num<T: std::str::FromStr>(&self, key: &str, default: T) -> Result<T> {
        match self.get(key) {
            None => Ok(default),
            Some(v) => v.parse().ok().with_context(|| format!("bad --{key}: {v}")),
        }
    }
}

/// Create a new output file: an existing one (an input, an earlier report) is never replaced.
pub(crate) fn create(path: &Path) -> Result<std::io::BufWriter<std::fs::File>> {
    let file = std::fs::File::create_new(path).with_context(|| path.display().to_string())?;
    Ok(std::io::BufWriter::new(file))
}

/// Print the report on one line, and to `--out` when given.
pub(crate) fn emit(report: &serde_json::Value, out: Option<&str>) -> Result<()> {
    if let Some(path) = out {
        let mut f = create(Path::new(path))?;
        writeln!(f, "{report}")?;
        f.flush()?;
    }
    println!("{report}");
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("score") => score::run(&args[1..]),
        Some("bench") => bench::run(&args[1..]),
        Some("firewall") => firewall::run(&args[1..]),
        #[cfg(feature = "llama")]
        Some(a) if a.starts_with("--") => gguf::main(),
        _ => bail!("usage: embed_bench <score|bench|firewall> [options]"),
    }
}
