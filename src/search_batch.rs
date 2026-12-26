//! Multi-database JSONL batch mode for `footnote search --batch -` (#1049).
//!
//! Reads one bounded JSONL request per stdin line, opens each request's database read-only
//! (refusing encrypted personal stores), canonicalizes model paths so the resident encoder pool
//! loads each embedding model at most once across databases, and writes one flushed JSON response
//! line per request on stdout.
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

/// Maximum accepted JSONL request line length in bytes (excluding trailing `\r\n` or `\n`).
pub(crate) const MAX_LINE_BYTES: usize = 64 * 1024;
/// Maximum bytes discarded while skipping the tail of an oversized line before aborting the stream.
const MAX_DISCARD_BYTES: usize = 16 * 1024 * 1024;
/// Maximum serialized JSON reply length per line (matches single-query `footnote search`).
const MAX_REPLY_BYTES: usize = 256_000;
/// Default `limit` when omitted in a JSONL request (matches single-query `footnote search`).
const DEFAULT_LIMIT: usize = 8;
/// Maximum `limit` accepted by public `search` / `hybrid_search`.
const MAX_LIMIT: usize = 20;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchRequest {
    pub(crate) db: PathBuf,
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) mode: Option<String>,
    #[serde(default)]
    pub(crate) model: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) technology: Option<String>,
    #[serde(default)]
    pub(crate) project: Option<String>,
    #[serde(default)]
    pub(crate) tested_version: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) per_source: Option<u8>,
    #[serde(default)]
    pub(crate) strict_hybrid: bool,
    #[serde(default)]
    pub(crate) reranker: Option<String>,
    #[serde(default)]
    pub(crate) rerank_pool: Option<u8>,
}

#[derive(Debug, PartialEq, Eq)]
enum LineRead {
    Eof,
    Line(String),
    InvalidUtf8,
    TooLong,
    StreamAborted,
}

/// Validate CLI-level constraints that clap does not enforce on parent options (e.g. top-level `--db`).
pub(crate) fn validate_cli(db: Option<&Path>, src: &str) -> Result<()> {
    if db.is_some() {
        bail!("--db cannot be used with `search --batch`; specify `db` per JSONL line");
    }
    if src != "-" {
        bail!("`search --batch` only accepts `-` (stdin), got {src:?}");
    }
    Ok(())
}

/// Entry point invoked by `app::run_cli` for `footnote search --batch -`.
/// Returns `0` when every request succeeded, `1` when any request or CLI check failed.
pub(crate) fn run_cli(db: Option<&Path>, src: &str) -> i32 {
    if let Err(e) = validate_cli(db, src) {
        let mut out = std::io::stdout().lock();
        if let Err(io_err) =
            write_raw_line(&mut out, &json!({ "error": e.to_string() }).to_string())
        {
            eprintln!("footnote: write search-batch error: {io_err:#}");
        }
        return 1;
    }
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    match run_batch(&mut stdin, &mut stdout) {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            eprintln!("footnote: search --batch: {e:#}");
            1
        }
    }
}

/// Process JSONL search requests from `reader` and emit one JSON line per request to `writer`.
/// Returns `Ok(true)` if all requests succeeded, `Ok(false)` if any line produced an error.
pub(crate) fn run_batch<R: BufRead, W: Write>(reader: &mut R, writer: &mut W) -> Result<bool> {
    run_batch_with(reader, writer, execute_request)
}

fn run_batch_with<R: BufRead, W: Write, F>(
    reader: &mut R,
    writer: &mut W,
    mut exec: F,
) -> Result<bool>
where
    F: FnMut(BatchRequest) -> Result<Value>,
{
    let mut line_no: usize = 0;
    let mut had_error = false;
    loop {
        match read_bounded_jsonl_line(reader, MAX_LINE_BYTES, MAX_DISCARD_BYTES)? {
            LineRead::Eof => break,
            LineRead::TooLong => {
                line_no += 1;
                had_error = true;
                write_error_line(
                    writer,
                    line_no,
                    &format!("request line exceeds {MAX_LINE_BYTES} byte limit"),
                )?;
            }
            LineRead::StreamAborted => {
                line_no += 1;
                had_error = true;
                write_error_line(
                    writer,
                    line_no,
                    &format!(
                        "request line exceeds {MAX_LINE_BYTES} byte limit; aborting oversized stream"
                    ),
                )?;
                break;
            }
            LineRead::InvalidUtf8 => {
                line_no += 1;
                had_error = true;
                write_error_line(writer, line_no, "request line is not valid UTF-8")?;
            }
            LineRead::Line(raw) => {
                line_no += 1;
                if raw.trim().is_empty() {
                    continue;
                }
                let req: BatchRequest = match serde_json::from_str(&raw) {
                    Ok(r) => r,
                    Err(e) => {
                        had_error = true;
                        write_error_line(writer, line_no, &format!("invalid request JSON: {e}"))?;
                        continue;
                    }
                };
                if let Err(e) = validate_request(&req) {
                    had_error = true;
                    write_error_line(writer, line_no, &e.to_string())?;
                    continue;
                }
                match exec(req) {
                    Ok(value) => {
                        let encoded = value.to_string();
                        if encoded.len() > MAX_REPLY_BYTES {
                            had_error = true;
                            write_error_line(
                                writer,
                                line_no,
                                "response exceeds 256k byte limit; narrow search",
                            )?;
                        } else {
                            write_raw_line(writer, &encoded)?;
                        }
                    }
                    Err(e) => {
                        had_error = true;
                        write_error_line(writer, line_no, &e.to_string())?;
                    }
                }
            }
        }
    }
    Ok(!had_error)
}

/// Read at most `max_bytes` of one line using `Read::take`, discarding any tail of an oversized
/// line up to `\n` (bounded by `max_discard` bytes) without allocating unbounded memory.
fn read_bounded_jsonl_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    max_discard: usize,
) -> std::io::Result<LineRead> {
    let mut buf = Vec::new();
    // Allow max_bytes + 2 bytes so a max_bytes line ending in "\r\n" completes in one pass.
    let take_cap = u64::try_from(max_bytes.saturating_add(2)).unwrap_or(u64::MAX);
    let n = reader.by_ref().take(take_cap).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(LineRead::Eof);
    }
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
        if buf.len() > max_bytes {
            return Ok(LineRead::TooLong);
        }
        return Ok(match String::from_utf8(buf) {
            Ok(s) => LineRead::Line(s),
            Err(_) => LineRead::InvalidUtf8,
        });
    }
    if buf.len() > max_bytes {
        let reached_boundary = discard_until_newline(reader, max_discard)?;
        return Ok(if reached_boundary {
            LineRead::TooLong
        } else {
            LineRead::StreamAborted
        });
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    Ok(match String::from_utf8(buf) {
        Ok(s) => LineRead::Line(s),
        Err(_) => LineRead::InvalidUtf8,
    })
}

fn discard_until_newline<R: BufRead>(reader: &mut R, max_discard: usize) -> std::io::Result<bool> {
    let mut discarded = 0usize;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(true);
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(true);
        }
        let len = chunk.len();
        reader.consume(len);
        discarded = discarded.saturating_add(len);
        if discarded > max_discard {
            return Ok(false);
        }
    }
}

fn write_raw_line<W: Write>(writer: &mut W, line: &str) -> Result<()> {
    writer
        .write_all(line.as_bytes())
        .context("write search-batch response")?;
    writer
        .write_all(b"\n")
        .context("write search-batch newline")?;
    writer.flush().context("flush search-batch output")?;
    Ok(())
}

fn write_error_line<W: Write>(writer: &mut W, line: usize, error: &str) -> Result<()> {
    let encoded = json!({ "error": error, "line": line }).to_string();
    write_raw_line(writer, &encoded)
}

fn validate_request(req: &BatchRequest) -> Result<()> {
    if req.db.as_os_str().is_empty() {
        bail!("db path must not be empty");
    }
    let limit = req.limit.unwrap_or(DEFAULT_LIMIT);
    if req.query.len() > 512 || req.query.trim().is_empty() || !(1..=MAX_LIMIT).contains(&limit) {
        bail!("query must be 1..512 bytes and limit 1..{MAX_LIMIT}");
    }
    if let Some(ps) = req.per_source
        && !(1..=20).contains(&ps)
    {
        bail!("per_source must be in 1..=20, got {ps}");
    }
    if let Some(mode) = req.mode.as_deref()
        && !matches!(mode, "lexical" | "hybrid")
    {
        bail!("mode must be \"lexical\" or \"hybrid\", got {mode:?}");
    }
    if req.mode.as_deref() == Some("lexical") && !req.model.is_empty() {
        bail!("--model requires --mode hybrid");
    }
    if req.strict_hybrid && req.mode.as_deref() == Some("lexical") {
        bail!("--strict-hybrid cannot be used with --mode lexical");
    }
    if req.rerank_pool.is_some() && req.reranker.is_none() {
        bail!("rerank_pool requires reranker");
    }
    if let Some(pool) = req.rerank_pool
        && !(2..=20).contains(&pool)
    {
        bail!("rerank_pool must be in 2..=20, got {pool}");
    }
    if req.reranker.is_some() && req.mode.as_deref() == Some("lexical") {
        bail!("--reranker cannot be used with --mode lexical");
    }
    Ok(())
}

/// Canonicalize a model directory path after rejecting symlinks, so different spellings of the
/// same directory map to a single resident encoder entry in `footnote_search::semantic`.
pub(crate) fn canonicalize_model_path(path: &Path) -> Result<PathBuf> {
    footnote_core::no_links(path)?;
    std::fs::canonicalize(path)
        .map_err(|e| anyhow::anyhow!("resolve model directory {}: {e}", path.display()))
}

fn canonicalize_models(models: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    models
        .into_iter()
        .map(|p| canonicalize_model_path(&p))
        .collect()
}

fn open_batch_db(db: &Path) -> Result<rusqlite::Connection> {
    if db.as_os_str().is_empty() {
        bail!("db path must not be empty");
    }
    footnote_core::no_links(db)?;
    if crate::app::personal_dir(db).is_some()
        || std::fs::canonicalize(db)
            .ok()
            .is_some_and(|canon| crate::app::personal_dir(&canon).is_some())
    {
        bail!(
            "refusing encrypted personal store {} in `search --batch`",
            db.display()
        );
    }
    let conn = footnote_search::store::open(db, false)?;
    if footnote_search::store::is_encrypted_conn(&conn) {
        bail!(
            "refusing encrypted database {} in `search --batch`",
            db.display()
        );
    }
    Ok(conn)
}

fn execute_request(req: BatchRequest) -> Result<Value> {
    let limit = req.limit.unwrap_or(DEFAULT_LIMIT);
    let conn = open_batch_db(&req.db)?;
    let requested_models = canonicalize_models(req.model)?;
    let resolved_models = crate::app::search_models(&conn, req.mode.as_deref(), requested_models)?;
    let models = canonicalize_models(resolved_models)?;
    let filters = crate::records::Filters {
        technology: req.technology,
        project: req.project,
        tested_version: req.tested_version,
        status: req.status,
        per_source: req.per_source.map(usize::from),
        only: None,
        only_set: None,
    };
    let rerank_cfg = if let Some(ref spec) = req.reranker {
        let state = footnote_core::state::state_dir()?;
        let model_dir = crate::models::resolve_reranker(&state, spec, true)?;
        let pool = req
            .rerank_pool
            .map_or(footnote_search::rerank::DEFAULT_POOL, usize::from);
        Some(footnote_search::rerank::RerankConfig {
            model_dir,
            pool,
            weight: None,
        })
    } else {
        None
    };
    if rerank_cfg.is_some() && models.is_empty() {
        bail!("--reranker requires hybrid search (embedding models with live vectors)");
    }
    let fetch_limit = match &rerank_cfg {
        Some(rcfg) if limit <= MAX_LIMIT => limit.max(rcfg.pool).min(MAX_LIMIT),
        _ => limit,
    };
    let mut out = if req.strict_hybrid {
        if models.is_empty() {
            if req.mode.as_deref() == Some("lexical") {
                bail!("--strict-hybrid cannot be used with --mode lexical");
            }
            bail!(
                "strict hybrid search requires embedding models with live vectors: pass `model` or run `footnote rebuild-embeddings`"
            );
        }
        filters.hybrid_search_strict(&conn, &req.query, fetch_limit, &models)?
    } else if models.is_empty() {
        footnote_search::store::search(&conn, &req.query, fetch_limit, &filters)?
    } else {
        crate::semantic::search(&conn, &req.query, fetch_limit, &filters, &models)?
    };
    if let Some(ref rcfg) = rerank_cfg {
        crate::app::rerank_library_results(&conn, &mut out, &req.query, limit, rcfg)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::Cursor;

    static POOL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn seed_db(path: &Path, doc_name: &str, heading: &str, body: &str) {
        let c = footnote_search::store::open(path, true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'notes',?1,'sha-doc',1,'indexed','md')",
            [doc_name],
        )
        .unwrap();
        footnote_search::store::add_chunk(&c, 1, heading, None, 1, body, heading).unwrap();
    }

    #[test]
    fn validate_cli_rejects_top_level_db_and_non_stdin_source() {
        assert!(validate_cli(None, "-").is_ok());
        let db_err = validate_cli(Some(Path::new("a.db")), "-").unwrap_err();
        assert!(db_err.to_string().contains("--db"), "{db_err:#}");
        let src_err = validate_cli(None, "requests.jsonl").unwrap_err();
        assert!(src_err.to_string().contains("`-`"), "{src_err:#}");
    }

    #[test]
    fn bounded_line_reader_handles_exact_cap_oversized_recovery_and_abort() {
        // Exact limit with \n and \r\n both succeed; limit + 1 triggers TooLong and next line recovers.
        let exact = "a".repeat(32);
        let over = "b".repeat(33);
        let huge = "c".repeat(200);
        let input = format!("{exact}\n{exact}\r\n{over}\n{huge}\nok-after\n");
        let mut cursor = Cursor::new(input.as_bytes());
        assert_eq!(
            read_bounded_jsonl_line(&mut cursor, 32, 1024).unwrap(),
            LineRead::Line(exact.clone())
        );
        assert_eq!(
            read_bounded_jsonl_line(&mut cursor, 32, 1024).unwrap(),
            LineRead::Line(exact)
        );
        assert_eq!(
            read_bounded_jsonl_line(&mut cursor, 32, 1024).unwrap(),
            LineRead::TooLong
        );
        assert_eq!(
            read_bounded_jsonl_line(&mut cursor, 32, 1024).unwrap(),
            LineRead::TooLong
        );
        assert_eq!(
            read_bounded_jsonl_line(&mut cursor, 32, 1024).unwrap(),
            LineRead::Line("ok-after".into())
        );
        assert_eq!(
            read_bounded_jsonl_line(&mut cursor, 32, 1024).unwrap(),
            LineRead::Eof
        );

        // Infinite stream without newline aborts cleanly at max_discard instead of looping forever.
        let mut inf = std::io::BufReader::new(std::io::repeat(b'x'));
        assert_eq!(
            read_bounded_jsonl_line(&mut inf, 32, 128).unwrap(),
            LineRead::StreamAborted
        );
    }

    #[test]
    fn batch_enforces_256k_reply_cap_and_continues_on_subsequent_lines() {
        let input = concat!(
            "{\"db\":\"a.db\",\"query\":\"big\"}\n",
            "\n",
            "{\"db\":\"b.db\",\"query\":\"small\"}\n"
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let all_ok = run_batch_with(&mut reader, &mut out, |req| {
            if req.query == "big" {
                Ok(json!({ "payload": "x".repeat(MAX_REPLY_BYTES + 100) }))
            } else {
                Ok(json!({ "ok": true, "db": req.db.display().to_string() }))
            }
        })
        .unwrap();
        assert!(!all_ok);
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["line"], 1);
        assert!(
            lines[0]["error"]
                .as_str()
                .unwrap()
                .contains("256k byte limit")
        );
        assert_eq!(lines[1]["ok"], true);
        assert_eq!(lines[1]["db"], "b.db");
    }

    #[test]
    fn canonicalized_model_keys_deduplicate_across_spellings_and_dbs() {
        let t = tempfile::tempdir().unwrap();
        let model_dir = t.path().join("models").join("fake-embed");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("manifest.json"), "{}").unwrap();
        let sibling = t.path().join("models").join("other");
        std::fs::create_dir_all(&sibling).unwrap();

        let spelling_a = model_dir.clone();
        let spelling_b = model_dir.join(".");
        let spelling_c = sibling.join("..").join("fake-embed");

        let canon_a = canonicalize_model_path(&spelling_a).unwrap();
        let canon_b = canonicalize_model_path(&spelling_b).unwrap();
        let canon_c = canonicalize_model_path(&spelling_c).unwrap();
        assert_eq!(canon_a, canon_b);
        assert_eq!(canon_a, canon_c);

        // Simulate a process-wide encoder pool keyed by canonical PathBuf across two DBs.
        let mut loaded_keys: HashSet<PathBuf> = HashSet::new();
        let mut load_count = 0usize;
        let input = format!(
            "{}\n{}\n{}\n",
            json!({"db": "db1.db", "query": "wal", "mode": "hybrid", "model": [spelling_a]}),
            json!({"db": "db2.db", "query": "wal", "mode": "hybrid", "model": [spelling_b]}),
            json!({"db": "db1.db", "query": "wal", "mode": "hybrid", "model": [spelling_c]}),
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let all_ok = run_batch_with(&mut reader, &mut out, |req| {
            let models = canonicalize_models(req.model)?;
            for m in &models {
                if loaded_keys.insert(m.clone()) {
                    load_count += 1;
                }
            }
            Ok(json!({ "db": req.db.display().to_string(), "models": models.len() }))
        })
        .unwrap();
        assert!(all_ok);
        assert_eq!(load_count, 1, "expected encoder pool load count == 1");
        assert_eq!(loaded_keys.len(), 1);
    }

    #[test]
    fn resident_encoder_loads_at_most_once_across_two_dbs_and_path_spellings() {
        let model = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("artifacts/models/minilm");
        if !model.join("manifest.json").is_file() {
            return;
        }
        let _guard = POOL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let db1 = t.path().join("alpha.db");
        let db2 = t.path().join("beta.db");
        seed_db(
            &db1,
            "alpha.md",
            "Alpha",
            "Write-ahead logging in alpha corpus allows concurrent readers.",
        );
        seed_db(
            &db2,
            "beta.md",
            "Beta",
            "Write-ahead logging in beta corpus enables crash recovery.",
        );
        for db in [&db1, &db2] {
            let mut c = footnote_search::store::open(db, true).unwrap();
            footnote_search::semantic::rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        }

        let canon = canonicalize_model_path(&model).unwrap();
        let alt_spelling = model.join(".");
        let parent_spelling = model.join("..").join("minilm");

        footnote_search::semantic::unload();
        let input = format!(
            "{}\n{}\n{}\n",
            json!({
                "db": db1,
                "query": "write-ahead logging",
                "mode": "hybrid",
                "model": [model],
                "strict_hybrid": true
            }),
            json!({
                "db": db2,
                "query": "write-ahead logging",
                "mode": "hybrid",
                "model": [alt_spelling],
                "strict_hybrid": true
            }),
            json!({
                "db": db1,
                "query": "concurrent readers",
                "mode": "hybrid",
                "model": [parent_spelling],
                "strict_hybrid": true
            }),
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let all_ok = run_batch(&mut reader, &mut out).unwrap();
        assert!(all_ok, "batch output: {}", String::from_utf8_lossy(&out));

        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        for line in &lines {
            assert_eq!(line["mode"], "hybrid_cc", "{line}");
            assert_eq!(line["lexical_fallback"], false, "{line}");
            assert!(line["with_vectors"].as_u64().unwrap_or(0) >= 1, "{line}");
        }
        assert!(
            lines[0]["results"][0]["path"]
                .as_str()
                .unwrap()
                .contains("alpha.md")
        );
        assert!(
            lines[1]["results"][0]["path"]
                .as_str()
                .unwrap()
                .contains("beta.md")
        );
        assert!(
            lines[2]["results"][0]["path"]
                .as_str()
                .unwrap()
                .contains("alpha.md")
        );

        assert_eq!(
            footnote_search::semantic::loaded_sessions(&canon),
            Some((true, false)),
            "expected resident query session keyed by canonical model path"
        );
        let loaded = footnote_search::semantic::unload();
        assert_eq!(
            loaded, 1,
            "expected exactly 1 resident encoder across 2 DBs and 3 path spellings"
        );
    }

    #[test]
    fn validate_request_checks_reranker_constraints() {
        let base =
            |mode: Option<&str>, reranker: Option<&str>, rerank_pool: Option<u8>| BatchRequest {
                db: PathBuf::from("a.db"),
                query: "rust ownership".into(),
                mode: mode.map(str::to_string),
                model: Vec::new(),
                limit: Some(5),
                technology: None,
                project: None,
                tested_version: None,
                status: None,
                per_source: None,
                strict_hybrid: false,
                reranker: reranker.map(str::to_string),
                rerank_pool,
            };
        assert!(
            validate_request(&base(Some("hybrid"), Some("bge-reranker-v2-m3"), Some(10))).is_ok()
        );
        assert!(validate_request(&base(Some("hybrid"), None, Some(10))).is_err());
        assert!(
            validate_request(&base(Some("hybrid"), Some("bge-reranker-v2-m3"), Some(1))).is_err()
        );
        assert!(
            validate_request(&base(Some("hybrid"), Some("bge-reranker-v2-m3"), Some(21))).is_err()
        );
        assert!(
            validate_request(&base(Some("lexical"), Some("bge-reranker-v2-m3"), Some(10))).is_err()
        );
    }
}
