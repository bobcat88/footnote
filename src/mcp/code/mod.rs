//! The code-graph tools of the MCP server: `footnote_code` and the code side of `footnote_find`.

mod batch;
mod git;
mod search;

use batch::{code_batch, expand_read_targets, parse_target_batch};
use search::code_search;

use super::args::optional_bool_opt;
use super::{
    Connection, Context, MAX_FILTER, MAX_RESPONSE, Path, PathBuf, Result, Value, app, bail,
    block_of, ensure, ensure_known_project, enum_arg, json, json_len, optional_text, pop_sized,
    resolve_mcp_root, truncate_chars,
};

/// Privacy-safe Lean C1 telemetry for `footnote_code` reads (#46): writes byte/token counts and
/// mode metadata to `<state>/usage/lean.jsonl` (gated by `usage.lean_log`), never source text or paths.
fn log_lean_code(stats: &footnote_code::GraphReadStats) {
    let row = json!({
        "t": footnote_core::now_ms(),
        "tool": "footnote_code",
        "op": stats.op,
        "mode": stats.mode,
        "before": stats.baseline_bytes,
        "after": stats.returned_bytes,
        "before_tokens": stats.baseline_tokens_est(),
        "after_tokens": stats.returned_tokens_est(),
        "outline_first": stats.outline_first,
        "fallback": stats.fallback,
        "symbols": stats.symbols_returned,
        "files": stats.files_touched,
    });
    crate::usage::append_lean_log(&row);
}

/// The code graph to read for `root`: its own, or the main repo's when `root` is a linked worktree (#719).
fn read_db(root: &Path) -> Option<PathBuf> {
    read_db_in(&crate::state::state_dir().ok()?, root)
}

fn read_db_in(state: &Path, root: &Path) -> Option<PathBuf> {
    app::resolve_code_db_in(state, root).ok()
}

/// An optional `1..=max` argument of `op`; the refusal shows a call that works (#1068).
pub(super) fn bounded_number(
    args: &Value,
    op: &str,
    key: &str,
    max: u64,
    default: u64,
) -> Result<usize> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default as usize),
        Some(v) => Ok(v
            .as_u64()
            .filter(|n| (1..=max).contains(n))
            .with_context(|| {
                format!(
                    r#"`{key}` must be 1 to {max} for op={op}; e.g. {{"op":"{op}","{key}":{default}}}"#
                )
            })? as usize),
    }
}

/// A regex refusal on one line with the usual fix: the parser's message is a multi-line drawing, so only its last
/// line is kept (#1068). Other errors are unchanged.
fn search_hint(error: anyhow::Error) -> anyhow::Error {
    let head = error.to_string();
    if !head.starts_with("invalid search regex") {
        return error;
    }
    let cause = error.root_cause().to_string();
    let reason = cause.lines().last().unwrap_or_default();
    let reason = reason.trim_start_matches("error: ");
    let head = head.replace(['\r', '\n'], " ");
    anyhow::anyhow!(
        r#"{head} ({reason}); escape a literal ( [ {{ with a backslash, e.g. "target":"foo\\(""#
    )
}

/// One-pattern `op=search`.
pub(super) fn hinted_search(root: &Path, patterns: &[String], limit: usize) -> Result<Value> {
    code_search(root, patterns, limit).map_err(search_hint)
}

/// `footnote_code`: validates the arguments, then runs one graph op or a batch on a known project.
pub(super) fn code_tool(args: &Value, session_meta: &super::SessionMeta) -> Result<Value> {
    let root = resolve_mcp_root(args, session_meta.root.as_deref())?;
    // Only projects Footnote knows (hook-recorded or code-indexed), never any folder on the machine (#211, #345).
    ensure_known_project(&crate::state::state_dir()?, &root)?;
    let op = enum_arg(
        args,
        "op",
        &[
            "symbol",
            "read",
            "impact",
            "trace",
            "outline",
            "unresolved",
            "map",
            "io",
            "dead",
            "stack",
            "frame",
            "refactor",
            "search",
            "orientation",
        ],
        "symbol",
    )?;
    let target_batch = parse_target_batch(args, "target", 20, 300)?;
    let target = if target_batch.is_some() {
        None
    } else {
        optional_text(args, "target", 300)?
    };
    let to = optional_text(args, "to", 300)?;
    let kind_arg = optional_text(args, "kind", 32)?;
    let base = base_ref_arg(args)?;
    let cut = optional_bool_opt(args, "cut")?;
    let path_arg = optional_text(args, "path", 300)?;
    let confidence_arg = optional_text(args, "confidence", 32)?;
    let status_arg = optional_text(args, "status", 32)?;
    let offset_raw = args.get("offset").filter(|v| !v.is_null());
    if op != "impact" && base.is_some() {
        bail!("`base` is only supported for op=impact");
    }
    if op != "trace" && cut.is_some() {
        bail!("`cut` is only supported for op=trace");
    }
    if op != "refactor" && (to.is_some() || kind_arg.is_some()) {
        bail!("`to` and `kind` are only supported for op=refactor");
    }
    if op != "dead"
        && (path_arg.is_some()
            || confidence_arg.is_some()
            || status_arg.is_some()
            || offset_raw.is_some())
    {
        bail!("`path`, `confidence`, `status`, and `offset` are only supported for op=dead");
    }
    let need = |what: &str| {
        let example = match op.as_str() {
            "search" => "fn main",
            "outline" => "src/lib.rs",
            "read" => "src/lib.rs:1-40",
            _ => "my_function",
        };
        target.as_deref().with_context(|| {
            format!(r#"op={op} needs `target`, {what}; e.g. {{"op":"{op}","target":"{example}"}}"#)
        })
    };
    let number = |key: &str, max: u64, default: u64| bounded_number(args, &op, key, max, default);
    if let Some(batch) = target_batch {
        return code_batch(&root, &op, &batch, args, &number).map_err(search_hint);
    }
    if op == "read"
        && let Some(t) = target.as_deref()
    {
        let (expanded, _) = expand_read_targets(&[t.to_string()]);
        if expanded.len() > 1 {
            return code_batch(&root, "read", &[t.to_string()], args, &number);
        }
    }
    match op.as_str() {
        "search" => {
            let pat = need("a regex or literal search pattern")?;
            let limit = number("limit", 50, 50)?;
            hinted_search(&root, &[pat.to_string()], limit)
        }
        // Compact architectural orientation (#657): blocks, entry points, deps, hotspots, and memories.
        "orientation" => super::orientation::orientation_tool(
            &root,
            number("depth", 5, 2)?,
            number(
                "limit",
                50,
                super::orientation::DEFAULT_SECTION_LIMIT as u64,
            )?,
        ),
        // Architecture map (blocks, inter-block links, outside packages) (#345); `target` keeps one block (#529).
        "map" => {
            let db = app::code_db_fresh(&root)?;
            let depth = number("depth", 5, 2)?;
            let mut map = crate::code_pool::global_pool().with_conn(&db, |c| {
                footnote_code::map_in(c, &db, depth, target.as_deref())
            })?;
            crate::find::add_block_memories(&mut map, &root);
            Ok(map)
        }
        // On-demand inputs and outputs map (files, config, env vars, tables, routes) (#16).
        "io" => {
            let db = read_db(&root);
            footnote_code::io_map(
                db.as_deref(),
                &root,
                footnote_code::IoMapOptions {
                    target,
                    limit: number("limit", 200, footnote_code::DEFAULT_IO_LIMIT as u64)?,
                },
            )
        }
        // Dead-code reachability analysis (#294, #1153, #1165).
        "dead" => {
            let limit = number("limit", 200, 200)?;
            let offset = match offset_raw {
                None => 0,
                Some(v) => v
                    .as_u64()
                    .filter(|&n| n <= 100_000)
                    .context("`offset` must be an integer from 0 to 100000 for op=dead")?
                    as usize,
            };
            app::code_dead_command(
                &root,
                &footnote_code::DeadSymbolsOptions {
                    path: path_arg,
                    confidence: confidence_arg,
                    status: status_arg,
                    limit,
                    offset,
                },
            )
        }
        // Read-only what-if deletion analysis (#1153): breaking callers, possible callers, and newly orphaned definitions.
        "trace" => {
            let sym = need("a symbol name")?;
            let cut = cut.unwrap_or(false);
            ensure!(
                cut,
                "op=trace requires `cut: true` (for callers only, use op=impact)"
            );
            let depth = number("depth", 6, 3)?;
            let limit = number("limit", 100, 50)?;
            app::code_trace_command(sym, cut, &root, depth, limit)
        }
        // The libraries the project uses, from manifests, else imports; reports the difference from the recorded
        // stack but records nothing (recording is `footnote stack` on the command line).
        "stack" => crate::stack::run(&root, &[], false),
        // Readiness score and open questions; read-only (answers are given with `footnote frame --set`).
        "frame" => crate::frame::run(&root, &[], false),
        // Unified graph-first read (#46): symbol body+callers+callees in one call, outline-first for large files,
        // guarded line slices (`path:start-end`), or clean fallback to normal Read/Grep/Glob.
        "read" => {
            let opts = footnote_code::ReadOptions {
                limit: number("limit", 100, 30)?,
                caller_snippets: optional_bool_opt(args, "callers")?,
                ..footnote_code::ReadOptions::default()
            };
            let db = app::code_db_fresh(&root)?;
            let target_read = need("a symbol, file path, or path:start-end slice")?;
            let (mut v, mut stats) = crate::code_pool::global_pool().with_conn(&db, |c| {
                footnote_code::graph_read_in(c, &db, &root, target_read, opts)
            })?;
            if let Some((query, files)) = read_related_target(&v) {
                let project = app::code_project(&root);
                let related = crate::find::related(&query, &files, 3, project.as_deref());
                if let Some(bytes) = attach_bounded_related(&mut v, related, MAX_RESPONSE) {
                    stats.returned_bytes = bytes;
                }
            }
            log_lean_code(&stats);
            Ok(v)
        }
        // A file's definitions and line ranges, to read one of them instead of the whole file (#46, #240).
        "outline" => {
            let db = app::code_db_fresh(&root)?;
            let path_arg = need("a file path")?;
            let lim = number("limit", 200, 150)?;
            let (v, stats) = crate::code_pool::global_pool().with_conn(&db, |c| {
                footnote_code::outline_bounded_in(c, &db, &root, path_arg, lim)
            })?;
            log_lean_code(&stats);
            Ok(v)
        }
        // Calls in a file or function the graph could not link, with candidates to grep.
        "unresolved" => {
            let db = app::code_db_fresh(&root)?;
            let target_u = need("a file or function")?;
            let limit = number("limit", 200, 50)?;
            crate::code_pool::global_pool().with_conn(&db, |c| {
                footnote_code::unresolved_in(c, &db, target_u, limit)
            })
        }
        // The callers up to `depth` levels, the tests reached and the anchored memories, before a change.
        // When `target` is omitted or `"diff"`, analyze the git diff against `base` (or working tree vs HEAD).
        "impact" => {
            let depth = number("depth", 6, 3)?;
            let limit = number("limit", 100, 30)?;
            match target.as_deref() {
                None | Some("diff") => app::code_impact_diff(&root, base.as_deref(), depth, limit),
                Some(sym) => {
                    ensure!(
                        base.is_none(),
                        "`base` applies only to diff impact (omit `target` or set `target=\"diff\"`)"
                    );
                    let mut v = app::code_impact(&root, sym, depth, limit)?;
                    annotate_impact_truncation(&mut v);
                    Ok(v)
                }
            }
        }
        // Read-only atomic refactor planner (#53): returns deterministic plan + conflicts; never writes files.
        "refactor" => {
            let raw_target = need("a target symbol or repo-relative source path")?;
            let new_target = to
                .as_deref()
                .context("op=refactor needs `to` (new symbol name or destination path)")?;
            let (refactor_kind, clean_target) =
                parse_mcp_refactor_kind(kind_arg.as_deref(), raw_target)?;
            // Fresh graph first, like every sibling op: stale line numbers would rewrite the wrong lines (#1120).
            let db = app::code_db_fresh(&root).ok().filter(|p| p.is_file());
            let plan = footnote_code::plan_refactor(
                db.as_deref(),
                &root,
                refactor_kind,
                clean_target,
                new_target,
            )?;
            Ok(plan.to_json())
        }
        _ => {
            let view = match (args["body"] == true, args["targeted"] == true) {
                (true, true) => bail!("use only one of `body` and `targeted`"),
                (true, false) => app::CodeView::Body,
                (false, true) => app::CodeView::Targeted,
                (false, false) => app::CodeView::Full,
            };
            let body_mode = match view {
                app::CodeView::Full => footnote_code::BodyMode::None,
                app::CodeView::Body => footnote_code::BodyMode::Full,
                app::CodeView::Targeted => footnote_code::BodyMode::Preview,
            };
            let name = need("a symbol name")?;
            let opts = footnote_code::ReadOptions {
                limit: number("limit", 100, 30)?,
                body: body_mode,
                caller_snippets: optional_bool_opt(args, "callers")?,
                ..footnote_code::ReadOptions::default()
            };
            let db = app::code_db_fresh(&root)?;
            let (mut v, stats) = crate::code_pool::global_pool().with_conn(&db, |c| {
                footnote_code::lookup_with_stats_in(c, &db, &root, name, opts)
            })?;
            log_lean_code(&stats);
            if view == app::CodeView::Targeted {
                v["expand"] = json!(
                    "Read path:lines (1-based, inclusive). Repeat without targeted for full links and related context. Re-index stale files first."
                );
                return Ok(v);
            }
            if v["symbols"].as_array().is_some_and(|s| !s.is_empty()) {
                let files: Vec<String> = v["symbols"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s["path"].as_str().map(String::from))
                    .collect();
                let project = app::code_project(&root);
                v["related"] = crate::find::related(name, &files, 3, project.as_deref());
            }
            Ok(v)
        }
    }
}

/// Add a concise hint when `impact` truncated matching definitions, callers, or tests (#1122, #1205).
fn annotate_impact_truncation(v: &mut Value) {
    if v["truncated"] == true {
        let walked = v["found"].as_array().map_or(0, Vec::len);
        let total = v["found_total"].as_u64().unwrap_or(walked as u64);
        v["note"] = if total > walked as u64 {
            json!(format!(
                "Walked {walked} of {total} matching definitions; narrow with `path::name` or `Owner::name`."
            ))
        } else {
            json!("Callers or tests were truncated; increase `limit` to see more.")
        };
    }
}

/// Resolve refactor kind and strip optional `rename:` / `move:` / `dissolve:` prefix on `target` (#53).
fn parse_mcp_refactor_kind<'a>(
    kind_arg: Option<&str>,
    raw_target: &'a str,
) -> Result<(footnote_code::RefactorKind, &'a str)> {
    use footnote_code::RefactorKind;
    let (prefix_kind, stripped) = if let Some(rest) = raw_target.strip_prefix("move:") {
        (Some(RefactorKind::Move), rest.trim())
    } else if let Some(rest) = raw_target.strip_prefix("dissolve:") {
        (Some(RefactorKind::Dissolve), rest.trim())
    } else if let Some(rest) = raw_target.strip_prefix("rename:") {
        (Some(RefactorKind::Rename), rest.trim())
    } else {
        (None, raw_target)
    };
    let explicit_kind = kind_arg.map(RefactorKind::parse).transpose()?;
    match (explicit_kind, prefix_kind) {
        (Some(e), Some(p)) if e != p => bail!(
            "`kind={}` disagrees with prefix in target `{raw_target}`",
            e.as_str()
        ),
        (Some(e), _) => Ok((e, stripped)),
        (None, Some(p)) => Ok((p, stripped)),
        (None, None) => Ok((RefactorKind::Rename, stripped)),
    }
}

/// Parse and validate an optional git base ref/range for `footnote_code(op="impact")`.
/// Control characters are checked on the raw input before trimming, and leading `-` flags are refused.
fn base_ref_arg(args: &Value) -> Result<Option<String>> {
    match args.get("base") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            if raw.chars().any(char::is_control) {
                bail!("invalid git diff base ref {raw:?}");
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > MAX_FILTER {
                bail!("`base` exceeds {MAX_FILTER} characters");
            }
            if trimmed.starts_with('-') {
                bail!("invalid git diff base ref {trimmed:?}");
            }
            Ok(Some(trimmed.to_string()))
        }
        Some(_) => bail!("`base` must be a string"),
    }
}

fn file_stem_or_path(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// Derive `(query_name, anchor_files)` for `crate::find::related` from a `footnote_code(op="read")` payload.
/// Returns `None` for fallback or unresolvable responses so empty/noisy context is never attached.
fn read_related_target(v: &Value) -> Option<(String, Vec<String>)> {
    match v["mode"].as_str()? {
        "symbol" => {
            let symbols = v["symbols"].as_array()?;
            let query_name = symbols
                .iter()
                .filter_map(|s| s["name"].as_str().map(str::trim))
                .find(|s| !s.is_empty())?;
            let mut files = Vec::new();
            for s in symbols {
                if let Some(p) = s["path"].as_str().map(str::trim).filter(|p| !p.is_empty())
                    && !files.iter().any(|existing| existing == p)
                {
                    files.push(p.to_string());
                }
            }
            Some((query_name.to_string(), files))
        }
        "slice" => {
            let path = v["path"]
                .as_str()
                .map(str::trim)
                .filter(|p| !p.is_empty())?;
            let mut enclosing_names = Vec::new();
            for s in v["enclosing_symbols"].as_array().into_iter().flatten() {
                if let Some(n) = s["name"].as_str().map(str::trim).filter(|n| !n.is_empty())
                    && !enclosing_names.iter().any(|existing| existing == n)
                {
                    enclosing_names.push(n.to_string());
                }
            }
            let mut files = vec![path.to_string()];
            let query_name = if let Some(first) = enclosing_names.first() {
                for extra in enclosing_names.iter().skip(1).take(4) {
                    if !files.iter().any(|existing| existing == extra) {
                        files.push(extra.clone());
                    }
                }
                first.clone()
            } else {
                file_stem_or_path(path)
            };
            Some((query_name, files))
        }
        "outline_first" | "file_slice" => {
            let path = v["path"]
                .as_str()
                .map(str::trim)
                .filter(|p| !p.is_empty())?;
            Some((file_stem_or_path(path), vec![path.to_string()]))
        }
        _ => None,
    }
}

fn related_has_hits(related: &Value) -> bool {
    related["memory"].as_array().is_some_and(|a| !a.is_empty())
        || related["library"].as_array().is_some_and(|a| !a.is_empty())
}

/// Hits to show, or corpora the fan-out deadline left unsearched: an empty answer that was cut short must say so (#1084).
fn related_worth_keeping(related: &Value) -> bool {
    related_has_hits(related) || related["skipped"].as_u64().is_some_and(|n| n > 0)
}

/// Attach non-empty `related` context to `v` while trimming `library` then `memory` hits if needed
/// so the serialized response stays within `max_bytes` (`MAX_RESPONSE`). Returns the serialized size
/// of `v` once `related` is attached (`None` when nothing was attached), measured without
/// re-serializing the whole response: `v` once, then only `related` per trim step.
fn attach_bounded_related(v: &mut Value, mut related: Value, max_bytes: usize) -> Option<usize> {
    if !related.is_object() || !related_worth_keeping(&related) {
        return None;
    }
    let obj = v.as_object_mut()?;
    obj.remove("related");
    let base = json_len(obj);
    // `,"related":` (or `"related":` into an empty object) plus the value, inside the same braces.
    let overhead = if obj.is_empty() { 10 } else { 11 };
    let mut related_len = json_len(&related);
    loop {
        let total = base + overhead + related_len;
        if total <= max_bytes {
            obj.insert("related".into(), related);
            return Some(total);
        }
        let removed = match related
            .get_mut("library")
            .and_then(Value::as_array_mut)
            .and_then(pop_sized)
        {
            Some(removed) => removed,
            None => related
                .get_mut("memory")
                .and_then(Value::as_array_mut)
                .and_then(pop_sized)?,
        };
        related_len -= removed;
        if !related_worth_keeping(&related) {
            return None;
        }
    }
}

fn graph_root_in(c: &Connection) -> Option<String> {
    c.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0))
        .ok()
}

#[cfg(feature = "memory")]
fn project_of_graph_root(root: &str) -> String {
    footnote_core::normalize_scope(&crate::hook::project_of(root))
}

#[cfg(not(feature = "memory"))]
fn project_of_graph_root(root: &str) -> String {
    let name = Path::new(root)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    footnote_core::normalize_scope(&name)
}

fn graph_has_file_in(c: &Connection, norm_path: &str) -> bool {
    c.query_row(
        "SELECT count(*) > 0 FROM files WHERE path = ?1",
        [norm_path],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

/// One symbol of a joined code answer, or `None` when the same title and place were already listed.
fn symbol_hit(
    seen: &mut std::collections::HashSet<(String, String)>,
    symbol: &Value,
    detail: String,
    block: &str,
) -> Option<Value> {
    let title = format!(
        "{} {}",
        truncate_chars(symbol["kind"].as_str().unwrap_or(""), 20),
        truncate_chars(symbol["name"].as_str().unwrap_or_default(), 200)
    );
    if !seen.insert((title.clone(), detail.clone())) {
        return None;
    }
    Some(json!({
        "title": title,
        "detail": detail,
        "snippet": truncate_chars(symbol["signature"].as_str().unwrap_or(""), 300),
        "block": block,
    }))
}

fn code_cross_links(
    #[cfg(feature = "memory")] mem_conn: Option<&Connection>,
    #[cfg(not(feature = "memory"))] _mem_conn: Option<&()>,
    anchors: &[&str],
    scope: Option<&str>,
    limit: usize,
) -> (Vec<i64>, Vec<Value>) {
    #[cfg(feature = "memory")]
    {
        let Some(conn) = mem_conn else {
            return (Vec::new(), Vec::new());
        };
        let keys: Vec<String> = anchors.iter().map(|s| (*s).to_string()).collect();
        let mems = crate::memory::anchored_in_scope(conn, &keys, scope, limit).unwrap_or_default();
        let ids: Vec<i64> = mems.iter().filter_map(|m| m["id"].as_i64()).collect();
        let briefs: Vec<Value> = mems
            .into_iter()
            .map(|m| {
                let mut brief = json!({
                    "id": m["id"],
                    "kind": m["kind"],
                    "scope": m["scope"],
                    "observed_at": m["observed_at"],
                    "text": truncate_chars(m["text"].as_str().unwrap_or(""), 200),
                });
                crate::memory::carry_external_origin(&m, &mut brief);
                brief
            })
            .collect();
        (ids, briefs)
    }
    #[cfg(not(feature = "memory"))]
    {
        let _ = (anchors, scope, limit);
        (Vec::new(), Vec::new())
    }
}

pub(super) fn joined_code(
    state: &Path,
    #[cfg(feature = "memory")] mem_conn: Option<&Connection>,
    #[cfg(not(feature = "memory"))] mem_conn: Option<&()>,
    query: &str,
    limit: usize,
    project: Option<&str>,
) -> Result<Value> {
    let Some(want) = project
        .map(footnote_core::normalize_scope)
        .filter(|p| !p.is_empty())
    else {
        return Ok(json!({"product": "code", "state": "empty", "results": []}));
    };
    let mut graphs: Vec<PathBuf> = std::fs::read_dir(state.join("code"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "db"))
        .collect();
    graphs.sort();
    let norm_path = query
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    let looks_like_file = norm_path.contains('/') || norm_path.contains('.');

    let segments: Vec<&str> = query.split("::").flat_map(|s| s.split('.')).collect();
    let valid_ident = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
    let is_symbol_query = !segments.is_empty() && segments.iter().all(|s| valid_ident(s));

    let mut results = Vec::new();
    let mut seen_results: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    let mut blocks = Vec::new();
    let mut any_graph = false;

    for g in &graphs {
        if results.len() >= limit {
            break;
        }
        let effective_scope = Some(want.as_str());

        // Query file-presence, outline, map, and symbol lookup on a single pooled connection per graph.
        let block_name = block_of(&norm_path, 2);
        let need_map = !blocks.iter().any(|b: &Value| b["name"] == block_name);
        let found = crate::code_pool::global_pool()
            .with_conn(g, |c| {
                // Strictly isolate joined code reads to graphs whose `meta.root` matches the caller project (#913).
                if !graph_root_in(c)
                    .filter(|r| !r.is_empty())
                    .is_some_and(|r| project_of_graph_root(&r) == want)
                {
                    return Ok(None);
                }
                let has_file = looks_like_file && graph_has_file_in(c, &norm_path);
                let outline_res = has_file
                    .then(|| footnote_code::outline_in(c, &norm_path))
                    .transpose()
                    .ok()
                    .flatten();
                let map_res = (has_file && need_map)
                    .then(|| footnote_code::map_in(c, g, 2, None).ok())
                    .flatten();
                let lookup_res = if is_symbol_query {
                    let symbol = *segments.last().unwrap_or(&query);
                    footnote_code::lookup_in(c, symbol, limit).ok()
                } else {
                    None
                };
                Ok(Some((has_file, outline_res, map_res, lookup_res)))
            })
            .ok()
            .flatten();
        let Some((has_file, outline_res, map_res, lookup_res)) = found else {
            continue;
        };
        any_graph = true;

        // 1. File path lookup: outline symbols + owning code-map block + scoped memory cross-links.
        if has_file {
            if let Some(map) = map_res
                && let Some(block_obj) = map["blocks"]
                    .as_array()
                    .and_then(|bs| bs.iter().find(|b| b["name"] == block_name))
            {
                let (mem_ids, mem_briefs) =
                    code_cross_links(mem_conn, &[&norm_path, &block_name], effective_scope, limit);
                let mut blk = block_obj.clone();
                blk["links"] = json!({"memory_ids": mem_ids});
                if !mem_briefs.is_empty() {
                    blk["memories"] = json!(mem_briefs);
                }
                blocks.push(blk);
            }
            if let Some(outline) = outline_res {
                for s in outline["symbols"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(limit)
                {
                    if results.len() >= limit {
                        break;
                    }
                    let sym_name = s["name"].as_str().unwrap_or_default();
                    let line = s["lines"][0].as_i64().unwrap_or(0);
                    let detail = format!("{norm_path}:{line}");
                    let Some(mut hit) = symbol_hit(&mut seen_results, s, detail, &block_name)
                    else {
                        continue;
                    };
                    let (mem_ids, _) =
                        code_cross_links(mem_conn, &[&norm_path, sym_name], effective_scope, limit);
                    hit["links"] = json!({"memory_ids": mem_ids, "block": block_name});
                    results.push(hit);
                }
            }
        }

        // 2. Symbol lookup: exact or qualified identifier + scoped memory cross-links.
        if let Some(v) = lookup_res {
            let qualifier = (segments.len() > 1).then(|| segments[..segments.len() - 1].join("::"));
            for s in v["symbols"].as_array().into_iter().flatten() {
                if results.len() >= limit {
                    break;
                }
                let path_str = s["path"].as_str().unwrap_or_default();
                let sym_name = s["name"].as_str().unwrap_or_default();
                let sig = s["signature"].as_str().unwrap_or_default();
                if let Some(ref q) = qualifier {
                    let ql = q.to_ascii_lowercase();
                    let hay = format!("{path_str} {sig} {sym_name}").to_ascii_lowercase();
                    if !hay.contains(&ql) && !ql.split("::").any(|part| hay.contains(part)) {
                        continue;
                    }
                }
                let block_name = block_of(path_str, 2);
                let line = s["lines"][0].as_i64().unwrap_or(0);
                let detail = format!("{}:{line}", truncate_chars(path_str, 400));
                let Some(mut hit) = symbol_hit(&mut seen_results, s, detail, &block_name) else {
                    continue;
                };
                hit["references"] = s["references"].clone();
                let (mem_ids, _) =
                    code_cross_links(mem_conn, &[path_str, sym_name], effective_scope, limit);
                hit["links"] = json!({"memory_ids": mem_ids, "block": block_name});
                results.push(hit);
            }
        }
    }

    if !any_graph {
        return Ok(json!({"product": "code", "state": "empty", "results": []}));
    }
    results.truncate(limit);
    let state_label = if !results.is_empty() || !blocks.is_empty() {
        "ok"
    } else if !looks_like_file && !is_symbol_query {
        "not_a_symbol"
    } else {
        "nothing_found"
    };
    let mut out = json!({
        "product": "code",
        "state": state_label,
        "results": results,
    });
    if !blocks.is_empty() {
        out["blocks"] = Value::Array(blocks);
    }
    Ok(out)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod skipped_tests {
    use super::*;

    /// #1084: a fan-out cut by its deadline with nothing found still says how many corpora it left out.
    #[test]
    fn attach_bounded_related_keeps_skipped_without_hits() {
        let related = json!({"memory": [], "library": [], "skipped": 7});
        let mut v = json!({"mode": "symbol"});
        let size = attach_bounded_related(&mut v, related.clone(), MAX_RESPONSE);
        assert_eq!(v["related"], related);
        assert_eq!(size, Some(json_len(&v)));

        // Trimming every hit away keeps the count too.
        let rich = json!({"memory": [], "library": [{"text": "x".repeat(500)}], "skipped": 7});
        let mut tight = json!({"mode": "symbol"});
        attach_bounded_related(&mut tight, rich, 200);
        assert_eq!(tight["related"], related);
    }
}
