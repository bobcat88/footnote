use super::*;

#[derive(Clone, Copy)]
enum CacheMode {
    Cold,
    WarmLocal,
    WarmShared,
}

impl CacheMode {
    fn label(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::WarmLocal => "warm_local",
            Self::WarmShared => "warm_shared",
        }
    }
}

#[derive(Default, Clone)]
struct RunSample {
    check: f64,
    snapshot: f64,
    facts: f64,
    write: f64,
    replace: f64,
    other: f64,
    total: f64,
    counters: PhaseCounters,
}

fn reset_instrumentation() {
    PHASES.with(|p| p.borrow_mut().clear());
    COUNTERS.with(|c| c.set(PhaseCounters::default()));
}

fn collect_sample(total: f64) -> RunSample {
    let ps = PHASES.with(|p| p.borrow().clone());
    let counters = COUNTERS.with(std::cell::Cell::get);
    let sum = |name: &str| -> f64 {
        ps.iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, d)| d.as_secs_f64() * 1000.0)
            .sum()
    };
    let check = sum("check");
    let snapshot = sum("snapshot");
    let facts = sum("facts");
    let write = sum("write");
    let replace = sum("replace");
    let other = (total - (check + snapshot + facts + write + replace)).max(0.0);
    RunSample {
        check,
        snapshot,
        facts,
        write,
        replace,
        other,
        total,
        counters,
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn stats_p50_p95(mut vals: Vec<f64>) -> (f64, f64) {
    vals.sort_by(f64::total_cmp);
    (percentile(&vals, 0.50), percentile(&vals, 0.95))
}

fn build_bench_repo(root: &Path, n_files: usize) -> Vec<PathBuf> {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"bench\"\n").unwrap();
    let per_dir = 50usize;
    let mut paths = Vec::with_capacity(n_files);
    for i in 0..n_files {
        let d = root.join(format!("m{}", i / per_dir));
        if i % per_dir == 0 {
            std::fs::create_dir_all(&d).unwrap();
        }
        let next = (i + 1) % n_files;
        let body = format!(
            "from m{}.f{next} import fn_{next}\n\ndef fn_{i}(x):\n    return fn_{next}(x + 1)\n",
            next / per_dir
        );
        let p = d.join(format!("f{i}.py"));
        std::fs::write(&p, body).unwrap();
        paths.push(p);
    }
    if std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let _ = std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(root)
            .output();
    }
    paths
}

fn edit_files(paths: &[PathBuf], count: usize, seq: usize) {
    let n = paths.len();
    let step = n.checked_div(count).unwrap_or(1).max(1);
    for k in 0..count {
        let i = (k * step) % n;
        let next = (i + 1) % n;
        let body = format!(
            "from m{}.f{next} import fn_{next}\n\ndef fn_{i}(x):\n    return fn_{next}(x + {seq})\n",
            next / 50
        );
        std::fs::write(&paths[i], body).unwrap();
    }
}

struct BenchCtx<'a> {
    root: &'a Path,
    db: &'a Path,
    paths: &'a [PathBuf],
    n_files: usize,
    seq: usize,
}

fn run_scenario_on(ctx: &mut BenchCtx<'_>, modified: usize, mode: CacheMode, iters: usize) {
    // Ensure a warm graph + L1/L2 caches before measuring.
    if matches!(mode, CacheMode::WarmLocal | CacheMode::WarmShared) {
        let _ = sync(ctx.root, ctx.db).unwrap();
    }
    let mut samples = Vec::with_capacity(iters);
    let total_runs = iters + 1; // 1 warmup + iters measured
    for run in 0..total_runs {
        ctx.seq += 1;
        if modified > 0 {
            edit_files(ctx.paths, modified, ctx.seq);
        }
        match mode {
            CacheMode::Cold => {
                remove_sqlite_files(&facts_path(ctx.db));
                if let Some(g) = global_facts_path(ctx.db) {
                    remove_sqlite_files(&g);
                }
            }
            CacheMode::WarmLocal => {}
            CacheMode::WarmShared => {
                remove_sqlite_files(&facts_path(ctx.db));
            }
        }
        forget_check(ctx.db);
        reset_instrumentation();
        let t0 = Instant::now();
        if modified == 0 {
            let r = check(ctx.db).unwrap();
            assert!(r.clean(), "expected clean check for modified=0");
        } else {
            let v = sync(ctx.root, ctx.db).unwrap();
            assert_eq!(v["sync"], "incremental", "{v}");
        }
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        if run > 0 {
            samples.push(collect_sample(elapsed));
        }
    }

    let (tot_p50, tot_p95) = stats_p50_p95(samples.iter().map(|s| s.total).collect());
    let (chk_p50, _) = stats_p50_p95(samples.iter().map(|s| s.check).collect());
    let (snp_p50, _) = stats_p50_p95(samples.iter().map(|s| s.snapshot).collect());
    let (fac_p50, _) = stats_p50_p95(samples.iter().map(|s| s.facts).collect());
    let (wrt_p50, _) = stats_p50_p95(samples.iter().map(|s| s.write).collect());
    let (rep_p50, _) = stats_p50_p95(samples.iter().map(|s| s.replace).collect());
    let (oth_p50, _) = stats_p50_p95(samples.iter().map(|s| s.other).collect());
    let last_c = samples.last().map(|s| s.counters).unwrap_or_default();
    eprintln!(
        "phase_bench files={} mod={modified} cache={} p50={tot_p50:.2}ms p95={tot_p95:.2}ms | \
         check={chk_p50:.2} snap={snp_p50:.2} facts={fac_p50:.2} write={wrt_p50:.2} repl={rep_p50:.2} other={oth_p50:.2} | \
         queried={} deser={} parsed={} bytes_read={}",
        ctx.n_files,
        mode.label(),
        last_c.files_queried,
        last_c.facts_deserialized,
        last_c.files_parsed,
        last_c.bytes_read,
    );
}

#[test]
#[ignore = "benchmark: set FOOTNOTE_RUN_BENCHES=1 to run"]
fn bench_incremental_phase_matrix() {
    if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none_or(|v| v != "1") {
        return;
    }
    if cfg!(debug_assertions) {
        eprintln!("bench_incremental_phase_matrix: skipped in debug build; run with --release");
        return;
    }
    let sizes: Vec<usize> = match std::env::var("FOOTNOTE_SYNC_BENCH_FILES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        Some(n) => vec![n.max(2)],
        None => vec![2400, 10000],
    };
    for n_files in sizes {
        let dir = match std::env::var_os("FOOTNOTE_BENCH_WORK_DIR") {
            Some(base) => tempfile::tempdir_in(base).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let root = dir.path().join("repo");
        let paths = build_bench_repo(&root, n_files);
        std::thread::sleep(Duration::from_nanos(
            u64::try_from(RACY_NS).unwrap_or(3_000_000_000) + 100_000_000,
        ));
        let db = dir.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();

        let iters = if n_files >= 10000 { 3 } else { 5 };
        let ten_pct = n_files / 10;
        let mod_counts = [0usize, 1, 10, ten_pct];
        let mut ctx = BenchCtx {
            root: &root,
            db: &db,
            paths: &paths,
            n_files,
            seq: 10,
        };
        for modified in mod_counts {
            if modified == 0 {
                run_scenario_on(&mut ctx, 0, CacheMode::WarmLocal, iters);
                continue;
            }
            for mode in [CacheMode::WarmLocal, CacheMode::WarmShared, CacheMode::Cold] {
                if n_files >= 10000 && !matches!(mode, CacheMode::WarmLocal) && modified != 1 {
                    continue;
                }
                run_scenario_on(&mut ctx, modified, mode, iters);
            }
        }
    }
}
