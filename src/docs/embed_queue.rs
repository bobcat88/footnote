use super::{Add, Context, Job, Path, PathBuf, Result, Value, bail, entries, jobs, json, root};

/// Whether background document embedding is paused (`library.embed_paused`, #632).
pub fn is_paused(state: &Path) -> bool {
    footnote_core::config::product_settings_arc(state, "library")
        .ok()
        .and_then(|v| v["embed_paused"].as_bool())
        .unwrap_or(false)
}

/// Configured CPU effort for background document embedding (`library.embed_effort`, default `medium`, #632).
pub(crate) fn effort(state: &Path) -> crate::cores::Effort {
    let settings = footnote_core::config::product_settings_arc(state, "library").ok();
    crate::cores::Effort::parse(
        settings
            .as_ref()
            .and_then(|v| v["embed_effort"].as_str())
            .unwrap_or("medium"),
    )
}

/// `footnote docs pause`: stop background document embedding after the batch in flight (#632).
pub fn pause(state: &Path) -> Result<Value> {
    footnote_core::config::set(state, "library.embed_paused", "true")?;
    Ok(json!({"paused": true}))
}

/// `footnote docs resume`: clear `library.embed_paused` and wake the background worker for queued or unfinished libraries (#632).
pub fn resume(state: &Path, models: &[PathBuf]) -> Result<Value> {
    footnote_core::config::set(state, "library.embed_paused", "false")?;
    let embedding = wake_with(state, models)?;
    Ok(json!({"paused": false, "embedding": embedding}))
}

/// Wake a background embedding worker for any queued or keyword-only cached doc sites when not paused.
pub fn wake(state: &Path) -> Result<Value> {
    wake_with(state, &[])
}

pub(crate) fn wake_with(state: &Path, models: &[PathBuf]) -> Result<Value> {
    if is_paused(state) {
        return Ok(json!("paused"));
    }
    let cur = now_with_queue(state, false);
    let mut seen = std::collections::HashSet::new();
    let mut candidates: Vec<(usize, PathBuf, bool)> = Vec::new();
    for (rank, db) in read_queue(state) {
        if seen.insert(db.clone()) {
            candidates.push((rank, db, true));
        }
    }
    for (_, _, db) in entries(state) {
        if seen.insert(db.clone()) {
            candidates.push((0, db, false));
        }
    }
    let todo: Vec<(std::cmp::Reverse<usize>, i64, PathBuf)> = candidates
        .into_iter()
        .filter_map(|(rank, db, from_queue)| {
            let (st, chunks) = status_with_total(&db, &cur, true);
            (st.0 == "keyword-only" || (from_queue && st.0 == "unreadable" && !db.exists()))
                .then_some((std::cmp::Reverse(rank), chunks, db))
        })
        .collect();
    if todo.is_empty() {
        return Ok(json!("nothing to embed"));
    }
    embed_todo(
        state,
        todo,
        &Add {
            url: None,
            from: None,
            site: None,
            version: None,
            max_pages: 0,
            models,
            no_embed: false,
            force: false,
        },
    )
}

/// A library's state with its `(done, total)` or `(position, total)` detail.
pub(crate) type Status = (&'static str, Option<(u64, u64)>);

/// The jobs and the embedding queue, read once per command.
pub(crate) struct Now {
    jobs: Vec<Value>,
    pub(crate) queue: Vec<PathBuf>,
}

impl Now {
    pub(crate) fn has_running_embed(&self) -> bool {
        self.jobs
            .iter()
            .any(|j| j["kind"] == "docs.embed" && j["state"] == "running")
    }
}

// Test-only counters of job-list reads and corpus opens, so tests can prove a probe skipped them (#536).
#[cfg(test)]
thread_local! {
    static PROBE_COUNTS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// `(jobs::list calls, corpus database opens)` on this thread since it started.
#[cfg(all(test, feature = "memory"))]
pub(crate) fn probe_counts() -> (usize, usize) {
    PROBE_COUNTS.with(std::cell::Cell::get)
}

pub(crate) fn now_with_queue(state: &Path, order_queue: bool) -> Now {
    #[cfg(test)]
    PROBE_COUNTS.with(|c| c.set((c.get().0 + 1, c.get().1)));
    let jobs = jobs::list(state)
        .ok()
        .and_then(|v| v["jobs"].as_array().cloned())
        .unwrap_or_default();
    let running_dbs: Vec<PathBuf> = jobs
        .iter()
        .filter(|j| j["kind"] == "docs.embed" && j["state"] == "running")
        .filter_map(|j| j["label"].as_str().map(PathBuf::from))
        .collect();
    let queue = if running_dbs.is_empty() {
        Vec::new()
    } else if order_queue {
        ordered_queue(state)
            .into_iter()
            .filter(|db| !running_dbs.iter().any(|r| r == db))
            .collect()
    } else {
        read_queue(state)
            .into_iter()
            .map(|(_, db)| db)
            .filter(|db| !running_dbs.iter().any(|r| r == db))
            .collect()
    };
    Now { jobs, queue }
}

#[cfg(test)]
pub(crate) fn now(state: &Path) -> Now {
    now_with_queue(state, true)
}

/// "embedding" with `(done, total)` while a live `docs.embed` job holds the database, "queued" with `(position, total)`
/// while it waits for the live worker, "unreadable" when opening the DB or reading counts fails with a non-missing-table
/// SQLite error, "ready" once every chunk has a vector, otherwise "keyword-only" (a corpus whose worker died is
/// keyword-only again, with the n/m already committed; its job shows as interrupted).
#[cfg(any(feature = "code", feature = "memory", test))]
pub(crate) fn status(db: &Path, now: &Now) -> Status {
    status_with_total(db, now, false).0
}

/// `status`, and with `want_total` the number of chunks in the database (as `chunk_count`, 0 when the database was not opened),
/// read in the same open.
pub(crate) fn status_with_total(db: &Path, now: &Now, want_total: bool) -> (Status, i64) {
    status_with_conn(db, now, None, want_total)
}

fn is_missing_table(err: &rusqlite::Error) -> bool {
    matches!(err, rusqlite::Error::SqliteFailure(_, Some(msg)) if msg.contains("no such table:"))
}

/// Read `(indexed_chunks, embedded_chunks, total_chunks)` from `c`.
/// Missing tables in a readable legacy DB count as `0`, while any other SQLite error
/// (corrupted, locked, unexpected SQL failure) is returned so callers never mistake it
/// for a confirmed empty embedding state.
pub(crate) fn read_embed_counts(
    c: &rusqlite::Connection,
    want_total: bool,
) -> rusqlite::Result<(i64, i64, i64)> {
    match c.query_row(
        "SELECT
            (SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'),
            (SELECT coalesce(max(n),0) FROM (SELECT count(*) n FROM embeddings e JOIN chunks c ON c.id=e.id JOIN sources s ON s.id=c.source_id WHERE e.kind='chunk' AND s.status='indexed' GROUP BY e.model)),
            CASE WHEN ?1 THEN (SELECT count(*) FROM chunks) ELSE 0 END",
        [want_total],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ) {
        Ok(counts) => Ok(counts),
        Err(err) if is_missing_table(&err) => {
            // Older corpora may lack embeddings. Keep counts available from the remaining tables.
            let count = |sql: &str| -> rusqlite::Result<i64> {
                match c.query_row(sql, [], |r| r.get::<_, i64>(0)) {
                    Ok(n) => Ok(n),
                    Err(e) if is_missing_table(&e) => Ok(0),
                    Err(e) => Err(e),
                }
            };
            let chunks = count(
                "SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'",
            )?;
            let embedded = count(
                "SELECT coalesce(max(n),0) FROM (SELECT count(*) n FROM embeddings e JOIN chunks c ON c.id=e.id JOIN sources s ON s.id=c.source_id WHERE e.kind='chunk' AND s.status='indexed' GROUP BY e.model)",
            )?;
            let total = if want_total {
                count("SELECT count(*) FROM chunks")?
            } else {
                0
            };
            Ok((chunks, embedded, total))
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn status_with_conn(
    db: &Path,
    now: &Now,
    conn: Option<&rusqlite::Connection>,
    want_total: bool,
) -> (Status, i64) {
    if let Some(status) = live_status(db, now) {
        return (status, 0);
    }
    let opened;
    let c = match conn {
        Some(c) => c,
        None => {
            #[cfg(test)]
            PROBE_COUNTS.with(|c| c.set((c.get().0, c.get().1 + 1)));
            let Ok(c) = crate::app::open(db, false) else {
                return (("unreadable", None), 0);
            };
            opened = c;
            &opened
        }
    };
    let Ok((chunks, embedded, total)) = read_embed_counts(c, want_total) else {
        return (("unreadable", None), 0);
    };
    (counts_status(chunks, embedded), total)
}

/// What a running job says about `db`: it holds it ("embedding") or will reach it ("queued").
pub(crate) fn live_status(db: &Path, now: &Now) -> Option<Status> {
    let label = db.to_string_lossy();
    let running = |j: &&Value| j["kind"] == "docs.embed" && j["state"] == "running";
    if let Some(j) = now
        .jobs
        .iter()
        .filter(running)
        .find(|j| j["label"] == label.as_ref())
    {
        let n = |k: &str| j[k].as_u64().unwrap_or(0);
        return Some(("embedding", Some((n("done"), n("total")))));
    }
    // shortcut: "a docs.embed job is running" stands for "the worker is alive"; between two libraries this reads
    // keyword-only for an instant. Upgrade if the Library list ever flickers.
    let pos = now.queue.iter().position(|q| q == db)?;
    now.has_running_embed()
        .then(|| ("queued", Some((pos as u64 + 1, now.queue.len() as u64))))
}

/// What a database's own chunk and vector counts say about it.
pub(crate) fn counts_status(chunks: i64, embedded: i64) -> Status {
    if chunks > 0 && embedded >= chunks {
        ("ready", None)
    } else if embedded > 0 {
        // A killed worker's batches are committed: show the real n/m, the next run resumes there.
        ("keyword-only", Some((embedded as u64, chunks as u64)))
    } else {
        ("keyword-only", None)
    }
}

pub(crate) fn chunk_count(db: &Path) -> i64 {
    crate::app::open(db, false)
        .ok()
        .and_then(|c| {
            c.query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
                .ok()
        })
        .unwrap_or(0)
}

/// Start one detached worker for the keyword-only corpora among `dbs`, smallest first so a big one never holds up the rest.
pub(crate) fn embed_missing(state: &Path, dbs: &[PathBuf], a: &Add) -> Result<Value> {
    let ranked: Vec<(usize, PathBuf)> = dbs.iter().map(|d| (0, d.clone())).collect();
    embed_ranked(state, &ranked, a)
}

/// Like `embed_missing`, most-imported library first, smallest first among equals.
pub(crate) fn embed_ranked(state: &Path, dbs: &[(usize, PathBuf)], a: &Add) -> Result<Value> {
    if a.no_embed {
        return Ok(json!("skipped (--no-embed)"));
    }
    let cur = now_with_queue(state, false);
    let todo: Vec<(std::cmp::Reverse<usize>, i64, PathBuf)> = dbs
        .iter()
        .filter_map(|(n, d)| {
            let (st, chunks) = status_with_total(d, &cur, true);
            (st.0 == "keyword-only").then_some((std::cmp::Reverse(*n), chunks, d.clone()))
        })
        .collect();
    embed_todo(state, todo, a)
}

pub(crate) fn embed_todo(
    state: &Path,
    mut todo: Vec<(std::cmp::Reverse<usize>, i64, PathBuf)>,
    a: &Add,
) -> Result<Value> {
    if a.no_embed {
        return Ok(json!("skipped (--no-embed)"));
    }
    if todo.is_empty() {
        return Ok(json!("nothing to embed"));
    }
    let models: Vec<PathBuf> = if a.models.is_empty() {
        crate::models::in_use(state)?
            .into_iter()
            .map(PathBuf::from)
            .collect()
    } else {
        a.models.to_vec()
    };
    if models.is_empty() {
        return Ok(json!(
            "no embedding models selected: keyword search only (`footnote models install`, `footnote models use`)"
        ));
    }
    todo.sort();
    // The live worker, if any, picks these up; otherwise the one started here drains the whole queue.
    enqueue(state, todo.iter().map(|(n, _, d)| (n.0, d.clone())))?;
    if is_paused(state) {
        return Ok(
            json!({"queued": todo.len(), "paused": true, "note": "embedding is paused (`footnote docs resume` continues where it stopped)"}),
        );
    }
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["docs", "embed"]);
    for m in &models {
        cmd.arg("--model").arg(m);
    }
    #[cfg(feature = "memory")]
    crate::hook::spawn_background(&mut cmd)?;
    #[cfg(not(feature = "memory"))]
    {
        use std::process::Stdio;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    Ok(
        json!({"started": todo.len(), "note": "search answers by keywords now and upgrades to hybrid as each library finishes; progress in `footnote jobs`"}),
    )
}

fn validate_queue_path(db: &Path) -> Result<&str> {
    let s = db
        .to_str()
        .with_context(|| format!("queue path is not valid UTF-8: {}", db.display()))?;
    if s.contains(['\n', '\r', '\t', '\0']) {
        bail!(
            "queue path contains forbidden control character: {:?}",
            db.display()
        );
    }
    Ok(s)
}

fn parse_queue(text: &str) -> Vec<(usize, PathBuf)> {
    text.lines()
        .filter_map(|l| {
            let (rank, db) = l.split_once('\t')?;
            Some((rank.parse().ok()?, PathBuf::from(db)))
        })
        .collect()
}

/// The machine-wide embedding queue (#628): one `<import rank>TAB<db>` line per library waiting for vectors.
pub(crate) fn with_queue<T>(
    state: &Path,
    f: impl FnOnce(&mut Vec<(usize, PathBuf)>) -> T,
) -> Result<T> {
    with_queue_writer(state, f, crate::atomic::write_bytes_atomic)
}

fn with_queue_writer<T>(
    state: &Path,
    f: impl FnOnce(&mut Vec<(usize, PathBuf)>) -> T,
    write: impl FnOnce(&Path, &[u8]) -> Result<()>,
) -> Result<T> {
    let dir = root(state);
    let queue_path = dir.join("embed-queue");
    let lock_path = dir.join("embed-queue.lock");
    footnote_core::no_links(&lock_path)?;
    footnote_core::no_links(&queue_path)?;
    footnote_core::state::ensure_private_dir(&dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    lock.lock()?; // released when `lock` drops
    footnote_core::no_links(&queue_path)?;
    let text = match footnote_core::state::open_regular_read(&queue_path) {
        Ok(mut file) => {
            use std::io::Read;
            let mut s = String::new();
            file.read_to_string(&mut s)
                .with_context(|| format!("read {}", queue_path.display()))?;
            s
        }
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            String::new()
        }
        Err(e) => return Err(e),
    };
    let mut q = parse_queue(&text);
    let before = q.clone();
    let out = f(&mut q);
    if q != before {
        let body = q
            .iter()
            .map(|(r, d)| Ok(format!("{r}\t{}\n", validate_queue_path(d)?)))
            .collect::<Result<String>>()?;
        write(&queue_path, body.as_bytes())?;
    }
    Ok(out)
}

pub(crate) fn enqueue(state: &Path, dbs: impl IntoIterator<Item = (usize, PathBuf)>) -> Result<()> {
    let mut validated = Vec::new();
    for (rank, db) in dbs {
        validate_queue_path(&db)?;
        validated.push((rank, db));
    }
    with_queue(state, |q| {
        for (rank, db) in validated {
            if !q.iter().any(|e| e.1 == db) {
                q.push((rank, db));
            }
        }
    })
}

pub(crate) fn read_queue(state: &Path) -> Vec<(usize, PathBuf)> {
    let dir = root(state);
    let queue_path = dir.join("embed-queue");
    let lock_path = dir.join("embed-queue.lock");
    if footnote_core::no_links(&lock_path).is_err() || footnote_core::no_links(&queue_path).is_err()
    {
        return Vec::new();
    }
    if !lock_path.exists() && !queue_path.exists() {
        return Vec::new();
    }
    let lock = match std::fs::File::open(&lock_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
            {
                Ok(f) => f,
                Err(_) => return Vec::new(),
            }
        }
        Err(_) => return Vec::new(),
    };
    if lock.lock_shared().is_err() {
        return Vec::new();
    }
    if footnote_core::no_links(&queue_path).is_err() {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(&queue_path) else {
        return Vec::new();
    };
    parse_queue(&text)
}

/// The next library to embed: most-imported first, then the fewest chunks.
pub(crate) fn pick(q: &[(usize, PathBuf)], mut size: impl FnMut(&Path) -> i64) -> Option<PathBuf> {
    q.iter()
        .min_by_key(|(rank, db)| (std::cmp::Reverse(*rank), size(db)))
        .map(|e| e.1.clone())
}

/// Open `db` once to read both total chunks (for queue sort) and remaining unembedded chunks (for ETA).
pub(crate) fn queue_counts(db: &Path) -> (i64, u64) {
    let Ok(c) = crate::app::open(db, false) else {
        return (0, 0);
    };
    c.query_row(
        "SELECT \
            (SELECT count(*) FROM chunks), \
            (SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'), \
            (SELECT coalesce(max(n),0) FROM (SELECT count(*) n FROM embeddings e JOIN chunks c ON c.id=e.id JOIN sources s ON s.id=c.source_id WHERE e.kind='chunk' AND s.status='indexed' GROUP BY e.model))",
        [],
        |r| {
            let total: i64 = r.get(0)?;
            let indexed: i64 = r.get(1)?;
            let embedded: i64 = r.get(2)?;
            Ok((total, (indexed - embedded).max(0) as u64))
        },
    )
    .unwrap_or((0, 0))
}

pub(crate) fn ordered_queue_with(state: &Path, size: impl Fn(&Path) -> i64) -> Vec<PathBuf> {
    let q = read_queue(state);
    let mut items: Vec<(usize, i64, PathBuf)> = q
        .into_iter()
        .map(|(rank, db)| (rank, size(&db), db))
        .collect();
    items.sort_by_key(|(rank, chunks, _)| (std::cmp::Reverse(*rank), *chunks));
    items.into_iter().map(|(_, _, db)| db).collect()
}

/// The embedding queue in the exact order `pick` will drain it, releasing the queue lock before SQLite opens.
pub(crate) fn ordered_queue(state: &Path) -> Vec<PathBuf> {
    ordered_queue_with(state, chunk_count)
}

pub(crate) fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

pub(crate) fn site_version(state: &Path, db: &Path) -> (String, String) {
    if let Ok(rel) = db.strip_prefix(root(state)) {
        let mut comps = rel.components();
        let site = comps
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        let version = comps
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        let version = version.strip_suffix(".db").unwrap_or(&version).to_string();
        if !site.is_empty() && !version.is_empty() {
            return (site, version);
        }
    }
    let name = db
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (name, String::new())
}

pub(crate) fn measured_rate(jobs: &[Value]) -> Option<f64> {
    let rate_of = |j: &Value| -> Option<f64> {
        let done = j["done"].as_u64()?;
        let started = j["started"].as_u64()?;
        let updated = j["updated"].as_u64()?;
        if done == 0 || updated <= started {
            return None;
        }
        let secs = (updated - started) as f64 / 1000.0;
        (secs > 0.0).then_some(done as f64 / secs)
    };
    jobs.iter()
        .filter(|j| j["kind"] == "docs.embed" && j["state"] == "running")
        .find_map(rate_of)
        .or_else(|| {
            jobs.iter()
                .filter(|j| {
                    j["kind"] == "docs.embed"
                        && matches!(j["state"].as_str(), Some("done" | "cancelled"))
                })
                .find_map(rate_of)
        })
}

/// Add measured `chunks_per_sec`, ETA, and `embed_queue` positions/ETAs to `footnote jobs` output.
pub fn attach_embed_queue(state: &Path, jobs_out: &mut Value) {
    attach_embed_queue_with(state, jobs_out, queue_counts);
}

pub(crate) fn attach_embed_queue_with(
    state: &Path,
    jobs_out: &mut Value,
    counts: impl Fn(&Path) -> (i64, u64),
) {
    let rate = jobs_out["jobs"].as_array().and_then(|j| measured_rate(j));
    let mut running_dbs = Vec::new();
    let mut running_remaining = 0u64;
    if let Some(jobs) = jobs_out["jobs"].as_array_mut() {
        for j in jobs.iter_mut() {
            if j["kind"] == "docs.embed" && j["state"] == "running" {
                if let Some(label) = j["label"].as_str() {
                    running_dbs.push(PathBuf::from(label));
                }
                let done = j["done"].as_u64().unwrap_or(0);
                let total = j["total"].as_u64().unwrap_or(0);
                let rem = total.saturating_sub(done);
                running_remaining += rem;
                if let Some(r) = rate
                    && r > 0.0
                    && total > 0
                {
                    let eta_s = (rem as f64 / r).ceil() as u64;
                    j["chunks_per_sec"] = json!((r * 10.0).round() / 10.0);
                    j["eta_seconds"] = json!(eta_s);
                    j["eta"] = json!(format_eta(eta_s));
                }
            }
        }
    }
    let mut waiting: Vec<(usize, i64, u64, PathBuf)> = read_queue(state)
        .into_iter()
        .filter(|(_, db)| !running_dbs.iter().any(|r| r == db))
        .map(|(rank, db)| {
            let (total, unembedded) = counts(&db);
            (rank, total, unembedded, db)
        })
        .collect();
    waiting.sort_by_key(|(rank, total, _, _)| (std::cmp::Reverse(*rank), *total));
    let queue_total = waiting.len();
    let mut cum_chunks = running_remaining;
    let queue_rows: Vec<Value> = waiting
        .into_iter()
        .enumerate()
        .map(|(i, (_, _, chunks, db))| {
            let pos = i + 1;
            cum_chunks += chunks;
            let (site, version) = site_version(state, &db);
            let mut row = json!({
                "id": if version.is_empty() { site.clone() } else { format!("{site}/{version}") },
                "site": site,
                "version": version,
                "db": db,
                "status": format!("queued {pos}/{queue_total}"),
                "queue_position": pos,
                "queue_total": queue_total,
                "chunks": chunks,
            });
            if let Some(r) = rate
                && r > 0.0
            {
                let eta_s = (cum_chunks as f64 / r).ceil() as u64;
                row["eta_seconds"] = json!(eta_s);
                row["eta"] = json!(format_eta(eta_s));
            }
            row
        })
        .collect();
    if let Some(r) = rate
        && r > 0.0
    {
        jobs_out["chunks_per_sec"] = json!((r * 10.0).round() / 10.0);
    }
    jobs_out["embed_queue"] = json!(queue_rows);
}

pub(crate) fn matches_target(state: &Path, db: &Path, target: &str) -> bool {
    if db.to_string_lossy() == target {
        return true;
    }
    let (site, version) = site_version(state, db);
    target == site || (!version.is_empty() && target == format!("{site}/{version}"))
}

/// Cancel a running `docs.embed` job or drop a queued library from `embed-queue`, keeping its keyword index intact.
pub fn cancel_job(state: &Path, id: &str) -> Result<Value> {
    let jobs = jobs::list(state)
        .ok()
        .and_then(|v| v["jobs"].as_array().cloned())
        .unwrap_or_default();
    if let Some(j) = jobs.iter().find(|j| {
        j["kind"] == "docs.embed"
            && j["state"] == "running"
            && (j["id"].as_str() == Some(id)
                || j["label"]
                    .as_str()
                    .is_some_and(|l| matches_target(state, Path::new(l), id)))
    }) {
        let job_id = j["id"].as_str().unwrap_or_default();
        let db = PathBuf::from(j["label"].as_str().unwrap_or_default());
        crate::state::ensure_private_dir(&state.join("jobs"))?;
        let cancel = jobs::cancel_path(state, job_id).context("invalid job id")?;
        footnote_core::no_links(&cancel)?;
        std::fs::write(cancel, b"1")?;
        with_queue(state, |q| q.retain(|e| e.1 != db))?;
        return Ok(json!({"cancelled": true, "id": job_id, "db": db, "was": "running"}));
    }
    let removed = with_queue(state, |q| {
        let before = q.len();
        let mut dropped = Vec::new();
        q.retain(|e| {
            if matches_target(state, &e.1, id) {
                dropped.push(e.1.clone());
                false
            } else {
                true
            }
        });
        (before - q.len(), dropped)
    })?;
    if removed.0 > 0 {
        return Ok(
            json!({"cancelled": true, "db": removed.1.first(), "removed": removed.1, "was": "queued"}),
        );
    }
    bail!("no running or queued embedding job matching '{id}'")
}

/// Drop one or more libraries from the embedding queue (or cancel them if running), keeping keyword search working.
pub fn skip_embed(state: &Path, names: &[String]) -> Result<Value> {
    let mut skipped = Vec::new();
    for name in names {
        skipped.push(cancel_job(state, name)?);
    }
    Ok(json!({"skipped": skipped}))
}

fn is_missing_metadata(meta: std::io::Result<std::fs::Metadata>) -> bool {
    matches!(meta, Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

/// Returns `true` only when `symlink_metadata` confirms `path` does not exist (`NotFound`).
/// Permission and transient errors return `false` so callers retain the entry for retry.
fn is_confirmed_missing(path: &Path) -> bool {
    is_missing_metadata(std::fs::symlink_metadata(path))
}

/// The detached worker: `dbs` join the queue, then whichever worker holds `embed.lock` drains it one library at a time,
/// applying the configured CPU effort (`low`, `medium`, `high`). A library leaves the queue once its run ends, so a crash
/// or `docs pause` resumes from the committed batches on the next run. A worker that finds the lock taken exits: the holder
/// takes its libraries.
pub fn embed(state: &Path, dbs: &[PathBuf], models: &[PathBuf]) -> Result<Value> {
    enqueue(state, dbs.iter().map(|d| (0, d.clone())))?;
    if is_paused(state) {
        return Ok(json!({"paused": true, "embedded": []}));
    }
    // This process embeds documents in bulk: a build with a GPU backend may use it (#657); the CPU path is the fallback.
    footnote_search::device::allow_gpu_for_bulk();
    let dir = root(state);
    let lock_path = dir.join("embed.lock");
    footnote_core::no_links(&lock_path)?;
    footnote_core::state::ensure_private_dir(&dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    let mut done = Vec::new();
    let mut current_effort = None;
    let mut retries: std::collections::HashMap<PathBuf, u8> = std::collections::HashMap::new();
    let mut failed: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    loop {
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => break,
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let mut paused = false;
        let mut chunk_counts: std::collections::HashMap<PathBuf, i64> =
            std::collections::HashMap::new();
        while let Some(db) = {
            let pending: Vec<(usize, PathBuf)> = read_queue(state)
                .into_iter()
                .filter(|(_, p)| !failed.contains(p))
                .collect();
            pick(&pending, |p| {
                *chunk_counts
                    .entry(p.to_path_buf())
                    .or_insert_with(|| chunk_count(p))
            })
        } {
            if is_paused(state) {
                paused = true;
                break;
            }
            if is_confirmed_missing(&db) {
                // Re-check under the queue lock so a concurrent rebuild that just recreated `db` is not dropped.
                let removed = with_queue(state, |q| {
                    if is_confirmed_missing(&db) {
                        q.retain(|e| e.1 != db);
                        true
                    } else {
                        false
                    }
                })?;
                if removed {
                    done.push(json!({
                        "db": db,
                        "ok": false,
                        "missing": true,
                        "error": format!("docs database no longer exists: {}", db.display()),
                    }));
                }
                continue;
            }
            // Serialised with `add`, `refresh`, `remove` and `corpora index` on this database.
            // Lock order: `embed.lock -> lock_entry -> embed-queue.lock`.
            let entry_lock = match super::store::lock_entry(&db) {
                Ok(lock) => lock,
                Err(err) => {
                    done.push(json!({
                        "db": db,
                        "ok": false,
                        "error": format!("{err:#}"),
                    }));
                    failed.insert(db);
                    continue;
                }
            };
            let out = embed_one(state, &db, models, &mut current_effort);
            let stopped_for_pause = out["paused"] == true;
            let cancelled = out["cancelled"] == true;
            let missing = out["missing"] == true;
            let transient_failure =
                out["ok"] != true && !stopped_for_pause && !cancelled && !missing;
            // A concurrent write may have added chunks after the embed pass read them: keep the library queued.
            let left_unembedded =
                out["ok"] == true && !stopped_for_pause && queue_counts(&db).1 > 0;
            let tries = retries.entry(db.clone()).or_insert(0);
            let retry_later = left_unembedded && *tries < 2;
            if retry_later {
                *tries += 1;
            }
            done.push(out);
            if stopped_for_pause {
                paused = true;
                break;
            }
            if transient_failure {
                failed.insert(db);
            } else if !retry_later {
                // Hold `entry_lock` across queue removal so a concurrent rebuild cannot enqueue a fresh DB that we drop.
                with_queue(state, |q| q.retain(|e| e.1 != db))?;
            }
            drop(entry_lock);
        }
        lock.unlock()?;
        if paused || is_paused(state) {
            return Ok(json!({"paused": true, "embedded": done}));
        }
        // A library queued after the last pick found the lock taken and its worker left: take it now.
        if with_queue(state, |q| q.iter().all(|(_, p)| failed.contains(p)))? {
            break;
        }
    }
    Ok(json!({"embedded": done}))
}

pub(crate) fn embed_one(
    state: &Path,
    db: &Path,
    models: &[PathBuf],
    current_effort: &mut Option<crate::cores::Effort>,
) -> Value {
    let mut job = match Job::start(state, "docs.embed", &db.to_string_lossy(), "chunks") {
        Ok(job) => job,
        Err(err) => {
            return json!({
                "db": db,
                "ok": false,
                "error": format!("{err:#}"),
            });
        }
    };
    let job_id = job.id().to_string();
    let mut total = 0;
    let mut paused = false;
    let mut cancelled = false;
    let missing = is_confirmed_missing(db);
    let r = (|| {
        anyhow::ensure!(!missing, "docs database no longer exists: {}", db.display());
        let mut c = crate::app::open(db, true)?;
        footnote_search::semantic::rebuild_while_in_state(&mut c, models, state, &mut |d, t| {
            total = t as u64;
            job.progress(d as u64, Some(total));
            let want = effort(state);
            if *current_effort != Some(want) {
                let prev = current_effort.replace(want);
                crate::cores::apply(want);
                if prev.is_some() {
                    footnote_search::semantic::unload();
                }
            }
            if jobs::is_cancelled(state, &job_id) {
                cancelled = true;
                return false;
            }
            if is_paused(state) {
                paused = true;
                return false;
            }
            true
        })
    })();
    if cancelled {
        job.cancel();
        jobs::clear_cancel(state, &job_id);
        return json!({"db": db, "ok": false, "cancelled": true});
    }
    if r.is_ok() && !paused {
        job.progress(total, Some(total)); // the throttled writes may stop short of the end
    }
    job.finish(&r);
    crate::status::note_embed_device(state);
    let mut out = json!({"db": db, "ok": r.is_ok(), "device": footnote_search::device::used()});
    match &r {
        Ok(rep) => {
            out["embedded"] = rep["embedded"].clone();
            out["cache_hits"] = rep["cache_hits"].clone();
            out["cache_misses"] = rep["cache_misses"].clone();
        }
        Err(err) => {
            out["error"] = json!(format!("{err:#}"));
            if missing {
                out["missing"] = json!(true);
            }
        }
    }
    if paused {
        out["paused"] = json!(true);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphaned_embedding_does_not_count_as_live() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("docs.db");
        let conn = crate::app::open(&db, true).unwrap();
        conn.execute_batch(
            "INSERT INTO sources (id, root, path, sha256, revision, status, extractor)
                 VALUES (1, '', 'doc', '', 1, 'indexed', '');
             INSERT INTO chunks (id, source_id, heading, line, text) VALUES (1, 1, '', 1, '');
             INSERT INTO embedding_models VALUES ('model', '', '', 1);
             INSERT INTO embeddings VALUES ('model', 'chunk', 2, '', '');",
        )
        .unwrap();
        let now = Now {
            jobs: Vec::new(),
            queue: Vec::new(),
        };
        assert_eq!(
            (
                status_with_conn(&db, &now, Some(&conn), false).0,
                queue_counts(&db)
            ),
            (("keyword-only", None), (1, 1))
        );
    }

    #[test]
    fn round_trip_enqueue_read_update() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let a = PathBuf::from("a.db");
        let b = PathBuf::from("b.db");

        assert!(read_queue(state).is_empty());
        enqueue(state, [(2, a.clone()), (5, b.clone())]).unwrap();
        // Duplicate enqueue does not add another entry.
        enqueue(state, [(9, a.clone())]).unwrap();
        assert_eq!(read_queue(state), vec![(2, a.clone()), (5, b.clone())]);

        // Update rank and remove an entry.
        with_queue(state, |q| {
            q.retain(|e| e.1 != a);
            q[0].0 = 7;
        })
        .unwrap();
        assert_eq!(read_queue(state), vec![(7, b)]);
    }

    #[test]
    fn atomic_rewrite_leaves_no_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        enqueue(state, [(1, PathBuf::from("first.db"))]).unwrap();
        with_queue(state, |q| q.push((3, PathBuf::from("second.db")))).unwrap();

        let mut names: Vec<_> = std::fs::read_dir(root(state))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["embed-queue", "embed-queue.lock"]);
    }

    #[test]
    fn failed_rewrite_preserves_prior_queue() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let a = PathBuf::from("a.db");
        let b = PathBuf::from("b.db");
        enqueue(state, [(4, a.clone())]).unwrap();

        let err = with_queue_writer(
            state,
            |q| q.push((9, b)),
            |_path, _bytes| bail!("simulated write failure"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
        assert_eq!(read_queue(state), vec![(4, a)]);
    }

    #[test]
    fn status_preserves_sqlite_read_failure_as_unreadable() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        // Present tables, but querying `embeddings` fails with a non-missing-table SQLite error.
        conn.execute_batch(
            "CREATE TABLE sources (id INTEGER PRIMARY KEY, status TEXT);
             CREATE TABLE chunks (id INTEGER PRIMARY KEY, source_id INTEGER);
             CREATE TABLE embeddings (broken INTEGER);",
        )
        .unwrap();
        let err = read_embed_counts(&conn, true).unwrap_err();
        assert!(!is_missing_table(&err));

        let now = Now {
            jobs: Vec::new(),
            queue: Vec::new(),
        };
        let (st, total) = status_with_conn(Path::new("broken.db"), &now, Some(&conn), true);
        assert_eq!(st, ("unreadable", None));
        assert_eq!(total, 0);
    }

    #[test]
    fn status_reports_legacy_db_without_embeddings_table_as_keyword_only() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sources (id INTEGER PRIMARY KEY, status TEXT);
             CREATE TABLE chunks (id INTEGER PRIMARY KEY, source_id INTEGER);
             INSERT INTO sources (id, status) VALUES (1, 'indexed');
             INSERT INTO chunks (id, source_id) VALUES (1, 1);",
        )
        .unwrap();
        assert_eq!(read_embed_counts(&conn, true).unwrap(), (1, 0, 1));

        let now = Now {
            jobs: Vec::new(),
            queue: Vec::new(),
        };
        let (st, total) = status_with_conn(Path::new("legacy.db"), &now, Some(&conn), true);
        assert_eq!(st, ("keyword-only", None));
        assert_eq!(total, 1);
    }

    #[test]
    fn read_queue_synchronizes_with_writer_on_embed_queue_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().to_path_buf();
        let first = PathBuf::from("first.db");
        let second = PathBuf::from("second.db");
        enqueue(&state, [(1, first.clone())]).unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let writer_state = state.clone();
        let writer_second = second.clone();
        let writer = std::thread::spawn(move || {
            with_queue(&writer_state, |q| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                q.push((2, writer_second));
            })
            .unwrap();
        });

        entered_rx.recv().unwrap();
        let reader_state = state.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let entries = read_queue(&reader_state);
            done_tx.send(entries).unwrap();
        });

        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(80))
                .is_err(),
            "read_queue must block while with_queue holds embed-queue.lock"
        );
        release_tx.send(()).unwrap();
        writer.join().unwrap();
        let observed = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        reader.join().unwrap();
        assert_eq!(observed, vec![(1, first), (2, second)]);
    }

    #[test]
    fn embed_one_reports_job_start_error_and_embed_keeps_transient_failures_queued() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();

        // Force Job::start to fail by blocking `<state>/jobs` with a regular file.
        let blocked_state = tempfile::tempdir().unwrap();
        std::fs::write(blocked_state.path().join("jobs"), b"not-a-dir").unwrap();
        let some_db = blocked_state.path().join("docs").join("a").join("1.0.db");
        let mut eff = None;
        let start_err = embed_one(blocked_state.path(), &some_db, &[], &mut eff);
        assert_eq!(start_err["ok"], false);
        assert!(start_err["missing"].is_null(), "{start_err}");
        assert!(
            start_err["error"].as_str().is_some_and(|e| !e.is_empty()),
            "Job::start failure must include error details: {start_err}"
        );

        // Distinguish missing DB (dropped from queue) from transient failure on existing DB (retained).
        let missing_db = root(state).join("gone").join("1.0.db");
        let corrupt_db = root(state).join("broken").join("1.0.db");
        std::fs::create_dir_all(corrupt_db.parent().unwrap()).unwrap();
        std::fs::write(&corrupt_db, b"not a sqlite database").unwrap();
        enqueue(state, [(1, missing_db.clone()), (0, corrupt_db.clone())]).unwrap();

        let report = embed(state, &[], &[]).unwrap();
        let rows = report["embedded"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{report}");

        let missing_row = rows
            .iter()
            .find(|r| r["db"] == missing_db.to_string_lossy().as_ref())
            .unwrap();
        assert_eq!(missing_row["ok"], false);
        assert_eq!(missing_row["missing"], true);
        assert!(
            missing_row["error"]
                .as_str()
                .is_some_and(|e| e.contains("no longer exists")),
            "{missing_row}"
        );

        let corrupt_row = rows
            .iter()
            .find(|r| r["db"] == corrupt_db.to_string_lossy().as_ref())
            .unwrap();
        assert_eq!(corrupt_row["ok"], false);
        assert!(corrupt_row["missing"].is_null(), "{corrupt_row}");
        assert!(
            corrupt_row["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{corrupt_row}"
        );

        assert_eq!(
            read_queue(state),
            vec![(0, corrupt_db)],
            "missing DB should be dropped while transient failure remains queued"
        );
    }

    #[test]
    fn missing_db_does_not_create_dir_or_lock_and_lock_error_is_per_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();

        let missing_dir = root(state).join("vanished");
        let missing_db = missing_dir.join("1.0.db");
        let blocked_db = root(state).join("blocked").join("1.0.db");
        std::fs::create_dir_all(blocked_db.parent().unwrap()).unwrap();
        std::fs::write(&blocked_db, b"not a sqlite database").unwrap();
        // A directory at the lock path forces `lock_entry` to fail for this entry only.
        std::fs::create_dir_all(blocked_db.with_extension("lock")).unwrap();
        let corrupt_db = root(state).join("other").join("1.0.db");
        std::fs::create_dir_all(corrupt_db.parent().unwrap()).unwrap();
        std::fs::write(&corrupt_db, b"not a sqlite database").unwrap();

        enqueue(
            state,
            [
                (2, missing_db.clone()),
                (1, blocked_db.clone()),
                (0, corrupt_db.clone()),
            ],
        )
        .unwrap();

        let report = embed(state, &[], &[]).unwrap();
        let rows = report["embedded"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{report}");

        assert!(
            !missing_dir.exists(),
            "embed must not create orphan dir or .lock for missing DB"
        );
        assert!(
            !missing_db.with_extension("lock").exists(),
            "embed must not create .lock for missing DB"
        );
        let missing_row = rows
            .iter()
            .find(|r| r["db"] == missing_db.to_string_lossy().as_ref())
            .unwrap();
        assert_eq!(missing_row["missing"], true);

        let blocked_row = rows
            .iter()
            .find(|r| r["db"] == blocked_db.to_string_lossy().as_ref())
            .unwrap();
        assert_eq!(blocked_row["ok"], false);
        assert!(blocked_row["missing"].is_null(), "{blocked_row}");

        let corrupt_row = rows
            .iter()
            .find(|r| r["db"] == corrupt_db.to_string_lossy().as_ref())
            .unwrap();
        assert_eq!(corrupt_row["ok"], false);

        assert_eq!(read_queue(state), vec![(1, blocked_db), (0, corrupt_db)]);
    }

    #[test]
    fn enqueue_rejects_control_chars_and_non_utf8_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let valid = PathBuf::from("ok.db");

        for bad in ["a\nb.db", "a\rb.db", "a\tb.db", "a\0b.db"] {
            let err = enqueue(state, [(1, valid.clone()), (0, PathBuf::from(bad))]).unwrap_err();
            assert!(
                err.to_string().contains("forbidden control character"),
                "{err}"
            );
            assert!(
                read_queue(state).is_empty(),
                "rejected batch must not partially enqueue"
            );
        }

        #[cfg(unix)]
        let non_utf8 = {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_vec(vec![0xff, b'a']))
        };
        #[cfg(windows)]
        let non_utf8 = {
            use std::os::windows::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_wide(&[0xD800, u16::from(b'a')]))
        };
        let err = enqueue(state, [(0, non_utf8)]).unwrap_err();
        assert!(err.to_string().contains("not valid UTF-8"), "{err}");
        assert!(read_queue(state).is_empty());

        enqueue(state, [(3, valid.clone())]).unwrap();
        assert_eq!(read_queue(state), vec![(3, valid)]);
    }

    #[test]
    fn is_confirmed_missing_only_matches_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("docs.db");
        std::fs::write(&file, b"x").unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        let absent = tmp.path().join("absent.db");

        assert!(!is_confirmed_missing(&file));
        assert!(!is_confirmed_missing(&dir));
        assert!(is_confirmed_missing(&absent));

        assert!(!is_missing_metadata(Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied"
        ))));
        assert!(!is_missing_metadata(Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "not a dir"
        ))));
        assert!(is_missing_metadata(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing"
        ))));
    }

    #[test]
    fn embed_retains_directory_db_instead_of_marking_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let dir_db = root(state).join("dir-not-file").join("1.0.db");
        std::fs::create_dir_all(&dir_db).unwrap();

        enqueue(state, [(0, dir_db.clone())]).unwrap();
        let report = embed(state, &[], &[]).unwrap();
        let rows = report["embedded"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{report}");
        assert_eq!(rows[0]["ok"], false, "{report}");
        assert!(rows[0]["missing"].is_null(), "{report}");
        assert_eq!(read_queue(state), vec![(0, dir_db)]);
    }
}
