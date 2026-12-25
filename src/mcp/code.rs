//! The code-graph tools of the MCP server: `footnote_code` and the code side of `footnote_find`.

#[cfg(feature = "code")]
use footnote_code::read::serialized_len;

use super::{
    Connection, Context, MAX_FILTER, MAX_RESPONSE, Path, PathBuf, Result, Value, app, bail,
    block_of_path, ensure, enum_arg, json, json_len, known_project, optional_text, pop_sized,
    truncate_chars,
};

/// Privacy-safe Lean C1 telemetry for `footnote_code` reads (#46): writes byte/token counts and
/// mode metadata to `<state>/usage/lean.jsonl` (gated by `usage.lean_log`), never source text or paths.
#[cfg(feature = "code")]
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

/// Validate `args["root"]` (or `session_root` when omitted/null), rejecting symlinks and
/// returning the canonicalized path so downstream `code_db` hashes match.
#[cfg(feature = "code")]
fn resolve_code_root(args: &Value, session_root: Option<&Path>) -> Result<PathBuf> {
    super::resolve_mcp_root(args, session_root)
}

/// `footnote_code`: validates the arguments, then runs one graph op or a batch on a known project.
#[cfg(feature = "code")]
/// The code graph to read for `root`: its own, or the main repo's when `root` is a linked worktree (#719).
fn read_db(root: &Path) -> Option<PathBuf> {
    read_db_in(&crate::state::state_dir().ok()?, root)
}

fn read_db_in(state: &Path, root: &Path) -> Option<PathBuf> {
    app::resolve_code_db_in(state, root).ok()
}

pub(super) fn code_tool(args: &Value, session_meta: &super::SessionMeta) -> Result<Value> {
    let root = resolve_code_root(args, session_meta.root.as_deref())?;
    // Only projects Footnote knows (hook-recorded or code-indexed), never any folder on the machine (#211, #345).
    if !known_project(&crate::state::state_dir()?, &root) {
        bail!(
            "{} is not a project Footnote knows: run `footnote code-index` or start an agent session there and try again",
            root.display()
        );
    }
    let op = enum_arg(
        args,
        "op",
        &[
            "symbol",
            "read",
            "impact",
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
    if op != "impact" && base.is_some() {
        bail!("`base` is only supported for op=impact");
    }
    if op != "refactor" && (to.is_some() || kind_arg.is_some()) {
        bail!("`to` and `kind` are only supported for op=refactor");
    }
    let need = |what: &str| {
        target
            .as_deref()
            .with_context(|| format!("op={op} needs `target`, {what}"))
    };
    let number = |key: &str, max: u64, default: u64| -> Result<usize> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(default as usize),
            Some(v) => Ok(v
                .as_u64()
                .filter(|n| (1..=max).contains(n))
                .with_context(|| format!("`{key}` must be 1 to {max} for op={op}"))?
                as usize),
        }
    };
    if let Some(batch) = target_batch {
        return code_batch(&root, &op, &batch, args, &number);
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
            code_search(&root, &[pat.to_string()], limit)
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
        // Opt-in COBOL dead-code reachability analysis (#294).
        "dead" => app::code_dead_command(&root),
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
                caller_snippets: optional_bool(args, "callers")?,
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
            crate::code_pool::global_pool()
                .with_conn(&db, |c| footnote_code::unresolved_in(c, &db, target_u, 50))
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
                    app::code_impact(&root, sym, depth, limit)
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
            let db = read_db(&root).filter(|p| p.is_file());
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
                caller_snippets: optional_bool(args, "callers")?,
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

/// Resolve refactor kind and strip optional `rename:` / `move:` / `dissolve:` prefix on `target` (#53).
#[cfg(feature = "code")]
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
#[cfg(feature = "code")]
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

#[cfg(feature = "code")]
fn parse_target_batch(
    args: &Value,
    key: &str,
    max_items: usize,
    max_item_bytes: usize,
) -> Result<Option<Vec<String>>> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    let Some(arr) = val.as_array() else {
        return Ok(None);
    };
    ensure!(!arr.is_empty(), "`{key}` array must not be empty");
    ensure!(
        arr.len() <= max_items,
        "`{key}` array exceeds max {max_items} items"
    );
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .with_context(|| format!("`{key}` array items must be strings"))?
            .trim();
        ensure!(!s.is_empty(), "`{key}` array items must not be empty");
        ensure!(
            s.len() <= max_item_bytes,
            "`{key}` item exceeds {max_item_bytes} bytes"
        );
        out.push(s.to_string());
    }
    Ok(Some(out))
}

#[cfg(feature = "code")]
fn compute_water_fill_budgets(lens: &[usize], budget: usize) -> Vec<usize> {
    let mut budgets = vec![0usize; lens.len()];
    if lens.is_empty() || budget == 0 {
        return budgets;
    }
    let mut order: Vec<(usize, usize)> = lens
        .iter()
        .copied()
        .enumerate()
        .map(|(i, l)| (l, i))
        .collect();
    order.sort_unstable_by_key(|&(l, _)| l);
    let mut remaining = budget;
    let mut left = lens.len();
    for (len, idx) in order {
        let fair = remaining / left;
        let alloc = len.min(fair);
        budgets[idx] = alloc;
        remaining -= alloc;
        left -= 1;
    }
    budgets
}

#[cfg(feature = "code")]
fn expand_read_targets(batch: &[String]) -> (Vec<String>, bool) {
    const MAX_EXPANDED_TARGETS: usize = 30;
    let mut out = Vec::with_capacity(batch.len());
    let mut truncated = false;
    for item in batch {
        if out.len() >= MAX_EXPANDED_TARGETS {
            truncated = true;
            break;
        }
        if let Some((prefix, suffix)) = item.rsplit_once(':')
            && suffix.contains(',')
            && suffix
                .split(',')
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit() || c == '-'))
        {
            for range in suffix.split(',') {
                if out.len() >= MAX_EXPANDED_TARGETS {
                    truncated = true;
                    break;
                }
                out.push(format!("{prefix}:{range}"));
            }
            continue;
        }
        out.push(item.clone());
    }
    (out, truncated)
}

#[cfg(feature = "code")]
fn code_batch(
    root: &Path,
    op: &str,
    batch: &[String],
    args: &Value,
    number: &dyn Fn(&str, u64, u64) -> Result<usize>,
) -> Result<Value> {
    const BATCH_MAX_BYTES: usize = 8_400;
    const READ_BATCH_MAX_BYTES: usize = 12_000;
    if op == "search" {
        let limit = number("limit", 50, 50)?;
        return code_search(root, batch, limit);
    }
    if !matches!(op, "outline" | "read" | "symbol" | "impact") {
        bail!("array `target` is only supported for op=outline, read, symbol, impact, or search");
    }
    let db = app::code_db_fresh(root)?;
    if op == "outline" {
        let limit = number("limit", 200, 150)?;
        let (entries, stats) = crate::code_pool::global_pool().with_conn(&db, |c| {
            footnote_code::outline_batch_entries_in(c, root, batch, limit)
        })?;
        log_lean_code(&stats);
        return Ok(pack_outline_batch(&entries, BATCH_MAX_BYTES));
    }

    if op == "read" {
        let (expanded, list_truncated) = expand_read_targets(batch);
        let limit = number("limit", 100, 30)?;
        let callers_opt = optional_bool(args, "callers")?.unwrap_or(false);
        let items = crate::code_pool::global_pool().with_conn(&db, |c| {
            let mut items: Vec<(String, Value)> = Vec::with_capacity(expanded.len());
            for item in &expanded {
                let opts = footnote_code::ReadOptions {
                    limit,
                    read_unindexed_files: true,
                    caller_snippets: Some(callers_opt),
                    ..footnote_code::ReadOptions::default()
                };
                let (v, stats) = footnote_code::graph_read_in(c, &db, root, item, opts)?;
                log_lean_code(&stats);
                items.push((item.clone(), v));
            }
            Ok(items)
        })?;
        return Ok(pack_read_batch(items, list_truncated, READ_BATCH_MAX_BYTES));
    }

    let limit = number("limit", 100, 30)?;
    let depth = (op == "impact")
        .then(|| number("depth", 6, 3))
        .transpose()?;
    let callers_opt = optional_bool(args, "callers")?.unwrap_or(false);
    let sym_opts = footnote_code::ReadOptions {
        limit,
        body: if args["body"] == true {
            footnote_code::BodyMode::Full
        } else if args["targeted"] == true {
            footnote_code::BodyMode::Preview
        } else {
            footnote_code::BodyMode::None
        },
        caller_snippets: Some(callers_opt),
        ..footnote_code::ReadOptions::default()
    };
    if op == "impact" {
        let project = app::code_project(root);
        let guard = footnote_code::GuardCtx::new(root);
        let impact_depth = depth.unwrap_or(3);
        return crate::code_pool::global_pool().with_conn(&db, |c| {
            collect_value_batch(op, batch, BATCH_MAX_BYTES, |item| {
                app::code_impact_in(
                    c,
                    &db,
                    Some(&guard),
                    item,
                    impact_depth,
                    limit,
                    project.as_deref(),
                )
            })
        });
    }
    // `symbol` is the op left: one reader for the whole batch.
    crate::code_pool::global_pool().with_conn(&db, |c| {
        collect_value_batch(op, batch, BATCH_MAX_BYTES, |item| {
            let (v, stats) = footnote_code::lookup_with_stats_in(c, &db, root, item, sym_opts)?;
            log_lean_code(&stats);
            Ok(v)
        })
    })
}

#[cfg(feature = "code")]
fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => bail!("`{key}` must be a boolean"),
    }
}

#[cfg(feature = "code")]
fn json_str_len(s: &str) -> usize {
    json_len(s)
}

#[cfg(feature = "code")]
fn json_inner_len(s: &str) -> usize {
    json_str_len(s).saturating_sub(2)
}

#[cfg(feature = "code")]
fn truncate_utf8_for_json(s: &str, max_json_inner: usize) -> &str {
    if max_json_inner == 0 {
        return "";
    }
    let mut end = s.floor_char_boundary(max_json_inner.min(s.len()));
    loop {
        let jlen = json_inner_len(&s[..end]);
        if jlen <= max_json_inner || end == 0 {
            return &s[..end];
        }
        let excess = jlen - max_json_inner;
        end = s.floor_char_boundary(end.saturating_sub(excess.max(1)));
    }
}

#[cfg(feature = "code")]
fn pack_outline_batch(entries: &[footnote_code::OutlineBatchEntry], max_bytes: usize) -> Value {
    let raw_lens: Vec<usize> = entries
        .iter()
        .map(|entry| json_inner_len(&entry.lines.join("\n")))
        .collect();
    let overhead = 56
        + entries
            .iter()
            .map(|entry| json_str_len(&entry.target) + 74)
            .sum::<usize>();
    let budgets = compute_water_fill_budgets(&raw_lens, max_bytes.saturating_sub(overhead));
    let mut results = Vec::with_capacity(entries.len());
    let mut any_truncated = false;
    for (i, entry) in entries.iter().enumerate() {
        let budget = budgets[i];
        let full_jlen = raw_lens[i];
        let (outline_str, file_truncated) = if full_jlen <= budget {
            (entry.lines.join("\n"), false)
        } else {
            any_truncated = true;
            let suffix_for = |rem: usize| -> String {
                if rem > 0 {
                    format!("\n... +{rem} more")
                } else {
                    String::new()
                }
            };
            let mut joined = String::new();
            let mut joined_len = 0usize;
            let mut kept_count = 0usize;
            for (line_idx, line) in entry.lines.iter().enumerate() {
                let rem_after = entry.total_symbols.saturating_sub(line_idx + 1);
                let suffix = suffix_for(rem_after);
                let cand_len = if joined.is_empty() {
                    json_inner_len(line)
                } else {
                    joined_len + 2 + json_inner_len(line)
                };
                if cand_len + json_inner_len(&suffix) <= budget {
                    if !joined.is_empty() {
                        joined.push('\n');
                    }
                    joined.push_str(line);
                    joined_len = cand_len;
                    kept_count += 1;
                } else {
                    if kept_count == 0 {
                        let first_suffix = suffix_for(entry.total_symbols.saturating_sub(1));
                        let first_s_jlen = json_inner_len(&first_suffix);
                        if budget >= first_s_jlen {
                            let avail = budget - first_s_jlen;
                            let trimmed_line = if avail >= 3 {
                                format!("{}...", truncate_utf8_for_json(line, avail - 3))
                            } else {
                                truncate_utf8_for_json(line, avail).to_string()
                            };
                            joined = format!("{trimmed_line}{first_suffix}");
                        }
                    } else {
                        let rem = entry.total_symbols.saturating_sub(kept_count);
                        joined.push_str(&suffix_for(rem));
                    }
                    break;
                }
            }
            if kept_count > 0 && kept_count == entry.lines.len() {
                let rem = entry.total_symbols.saturating_sub(kept_count);
                joined.push_str(&suffix_for(rem));
            }
            (joined, true)
        };
        results.push(json!({
            "target": entry.target,
            "outline": outline_str,
            "total_symbols": entry.total_symbols,
            "truncated": file_truncated,
        }));
    }
    let mut payload = json!({
        "batch": true,
        "op": "outline",
        "results": results,
        "truncated": any_truncated,
    });
    clamp_batch_payload(&mut payload, "outline", max_bytes);
    payload
}

#[cfg(feature = "code")]
fn pack_read_batch(
    mut items: Vec<(String, Value)>,
    list_truncated: bool,
    max_bytes: usize,
) -> Value {
    let mut hoisted_graph: Option<Value> = None;
    for (_, val) in &mut items {
        if let Some(obj) = val.as_object_mut()
            && let Some(g) = obj.remove("graph")
            && !g.is_null()
            && hoisted_graph.is_none()
        {
            hoisted_graph = Some(g);
        }
    }
    let graph_overhead = hoisted_graph
        .as_ref()
        .and_then(|g| serde_json::to_string(g).ok())
        .map_or(0, |s| s.len() + 9);
    let lens: Vec<usize> = items.iter().map(|(_, v)| serialized_len(v)).collect();
    let items_overhead = 56
        + items
            .iter()
            .map(|(item, _)| json_str_len(item) + 26)
            .sum::<usize>();
    let raw_items_total: usize = lens.iter().sum();
    let reserve_graph = if items_overhead + graph_overhead + raw_items_total <= max_bytes {
        graph_overhead
    } else {
        0
    };
    let overhead = items_overhead + reserve_graph;
    let budgets = compute_water_fill_budgets(&lens, max_bytes.saturating_sub(overhead));
    let mut results = Vec::with_capacity(items.len());
    let mut truncated = list_truncated;
    for (i, (item, mut val)) in items.into_iter().enumerate() {
        if trim_read_value_to_budget(&mut val, budgets[i]) {
            truncated = true;
        }
        results.push(json!({ "target": item, "result": val }));
    }
    let mut payload = json!({
        "batch": true,
        "op": "read",
        "results": results,
        "truncated": truncated,
    });
    if let Some(g) = hoisted_graph {
        payload["graph"] = g;
        if serde_json::to_string(&payload)
            .map(|s| s.len())
            .unwrap_or(usize::MAX)
            > max_bytes
            && let Some(obj) = payload.as_object_mut()
        {
            obj.remove("graph");
        }
    }
    clamp_batch_payload(&mut payload, "result", max_bytes);
    payload
}

#[cfg(feature = "code")]
fn try_push_batch_value(
    base_envelope: usize,
    results: &mut Vec<Value>,
    running_results_bytes: &mut usize,
    truncated: &mut bool,
    item: &str,
    mut val: Value,
    max_bytes: usize,
) -> bool {
    if results.is_empty() {
        let first_overhead = json_str_len(item) + 23;
        let first_budget = max_bytes.saturating_sub(base_envelope + first_overhead);
        if trim_read_value_to_budget(&mut val, first_budget) {
            *truncated = true;
        }
        let entry = json!({ "target": item, "result": val });
        *running_results_bytes += serialized_len(&entry);
        results.push(entry);
        return true;
    }
    let entry = json!({ "target": item, "result": val });
    let entry_len = serialized_len(&entry);
    if base_envelope + *running_results_bytes + 1 + entry_len > max_bytes {
        *truncated = true;
        return false;
    }
    *running_results_bytes += 1 + entry_len;
    results.push(entry);
    true
}

#[cfg(feature = "code")]
fn finalize_value_batch(op: &str, results: Vec<Value>, truncated: bool, max_bytes: usize) -> Value {
    let mut payload = json!({
        "batch": true,
        "op": op,
        "results": results,
        "truncated": truncated,
    });
    clamp_batch_payload(&mut payload, "result", max_bytes);
    payload
}

#[cfg(feature = "code")]
fn clamp_batch_payload(payload: &mut Value, single_field: &str, max_bytes: usize) {
    while serialized_len(payload) > max_bytes {
        payload["truncated"] = json!(true);
        if serialized_len(payload) <= max_bytes {
            break;
        }
        let len = payload["results"].as_array().map_or(0, Vec::len);
        if len > 1 {
            let mut size = serialized_len(payload);
            if let Some(arr) = payload["results"].as_array_mut() {
                while size > max_bytes && arr.len() > 1 {
                    let Some(removed) = pop_sized(arr) else {
                        break;
                    };
                    size -= removed;
                }
            }
            continue;
        }
        if len == 1 {
            let before = serialized_len(payload);
            let excess = before.saturating_sub(max_bytes);
            if single_field == "outline" {
                let Some(s) = payload["results"][0]["outline"]
                    .as_str()
                    .map(str::to_string)
                else {
                    break;
                };
                if s.is_empty() {
                    if let Some(arr) = payload["results"].as_array_mut() {
                        arr.pop();
                    }
                    break;
                }
                let target_jlen = json_inner_len(&s).saturating_sub(excess);
                let mut cut = if target_jlen >= 3 {
                    format!("{}...", truncate_utf8_for_json(&s, target_jlen - 3))
                } else {
                    String::new()
                };
                if cut.len() >= s.len() {
                    cut.clear();
                }
                payload["results"][0]["outline"] = json!(cut);
                payload["results"][0]["truncated"] = json!(true);
            } else {
                let val = &mut payload["results"][0]["result"];
                let cur_val_len = serialized_len(val);
                let target_budget = cur_val_len.saturating_sub(excess);
                if cur_val_len == 0 || target_budget >= cur_val_len {
                    if let Some(arr) = payload["results"].as_array_mut() {
                        arr.pop();
                    }
                    break;
                }
                if !trim_read_value_to_budget(val, target_budget) {
                    if let Some(arr) = payload["results"].as_array_mut() {
                        arr.pop();
                    }
                    break;
                }
            }
            let after = serialized_len(payload);
            if after <= max_bytes {
                break;
            }
            if after >= before {
                if let Some(arr) = payload["results"].as_array_mut() {
                    arr.pop();
                }
                break;
            }
        } else {
            break;
        }
    }
}

#[cfg(feature = "code")]
fn collect_value_batch(
    op: &str,
    batch: &[String],
    max_bytes: usize,
    mut fetch: impl FnMut(&str) -> Result<Value>,
) -> Result<Value> {
    let base_envelope = 53 + op.len();
    let mut results = Vec::with_capacity(batch.len());
    let mut running_results_bytes = 0usize;
    let mut truncated = false;
    for item in batch {
        let val = fetch(item)?;
        if !try_push_batch_value(
            base_envelope,
            &mut results,
            &mut running_results_bytes,
            &mut truncated,
            item,
            val,
            max_bytes,
        ) {
            break;
        }
    }
    Ok(finalize_value_batch(op, results, truncated, max_bytes))
}

#[cfg(feature = "code")]
fn glob_to_regex(pat: &str) -> Result<regex::Regex> {
    let mut re = String::from("^");
    let chars: Vec<char> = pat.trim().chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        re.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        re.push_str(".*");
                        i += 2;
                    }
                } else {
                    re.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                re.push_str("[^/]");
                i += 1;
            }
            '{' => {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '}') {
                    let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                    let alts: Vec<String> = inner.split(',').map(regex::escape).collect();
                    re.push_str("(?:");
                    re.push_str(&alts.join("|"));
                    re.push(')');
                    i += rel_end + 2;
                } else {
                    re.push_str("\\{");
                    i += 1;
                }
            }
            c => {
                re.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }
    re.push('$');
    regex::RegexBuilder::new(&re)
        .size_limit(256 * 1024)
        .dfa_size_limit(256 * 1024)
        .build()
        .with_context(|| format!("invalid glob pattern: {pat}"))
}

#[cfg(feature = "code")]
fn is_git_component(seg: &std::ffi::OsStr) -> bool {
    footnote_code::read::is_git_segment(&seg.to_string_lossy())
}

#[cfg(feature = "code")]
fn validate_readonly_branch_or_tag(sub: &str, args: &[&str]) -> Result<()> {
    const BRANCH_STANDALONES: &[&str] = &[
        "--show-current",
        "--list",
        "-l",
        "-a",
        "--all",
        "-r",
        "--remotes",
        "-v",
        "-vv",
        "--verbose",
        "--no-abbrev",
        "--abbrev",
        "--no-color",
        "--color",
        "--merged",
        "--no-merged",
        "--contains",
        "--no-contains",
        "--points-at",
        "-i",
        "--ignore-case",
    ];
    const BRANCH_EQ_FLAGS: &[&str] = &[
        "--sort",
        "--format",
        "--merged",
        "--no-merged",
        "--contains",
        "--no-contains",
        "--points-at",
        "--abbrev",
        "--color",
    ];
    const TAG_STANDALONES: &[&str] = &[
        "--list",
        "-l",
        "-n",
        "--no-color",
        "--color",
        "--merged",
        "--no-merged",
        "--contains",
        "--no-contains",
        "--points-at",
        "-i",
        "--ignore-case",
    ];
    const TAG_EQ_FLAGS: &[&str] = &[
        "--sort",
        "--format",
        "--merged",
        "--no-merged",
        "--contains",
        "--no-contains",
        "--points-at",
        "--color",
    ];

    let (standalones, eq_flags) = if sub == "branch" {
        (BRANCH_STANDALONES, BRANCH_EQ_FLAGS)
    } else {
        (TAG_STANDALONES, TAG_EQ_FLAGS)
    };

    let mut has_list = false;
    for &tok in args {
        if tok == "--" {
            bail!("git:{sub} disallowed separator '--'");
        }
        if matches!(tok, "--list" | "-l") {
            has_list = true;
            continue;
        }
        if tok.starts_with('-') {
            if let Some((flag, _val)) = tok.split_once('=') {
                if eq_flags.contains(&flag) {
                    continue;
                }
                bail!("git:{sub} disallowed flag {flag}");
            }
            if sub == "tag" && tok.starts_with("-n") && tok[2..].chars().all(|c| c.is_ascii_digit())
            {
                continue;
            }
            if standalones.contains(&tok) {
                continue;
            }
            bail!("git:{sub} disallowed flag {tok} (use --flag=value for value options)");
        }
        if !has_list {
            bail!("git:{sub} positional ref arguments require --list");
        }
    }
    Ok(())
}

#[cfg(feature = "code")]
fn is_outside_git_path_arg(tok: &str) -> bool {
    use std::path::Component;
    tok.starts_with('/')
        || tok.starts_with('\\')
        || Path::new(tok).is_absolute()
        || Path::new(tok).components().any(|c| {
            matches!(
                c,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
        || tok.split(['/', '\\']).any(|seg| seg == "..")
}

#[cfg(feature = "code")]
fn normalize_git_rel_path(raw: &str) -> Option<(PathBuf, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/dev/null" {
        return Some((PathBuf::new(), false));
    }
    let trailing_slash = trimmed.ends_with('/') || trimmed.ends_with('\\');
    let mut rel = PathBuf::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        rel.push(seg);
    }
    Some((rel, trailing_slash))
}

#[cfg(feature = "code")]
fn is_git_path_ignored(
    ignore: &mut crate::grep::FootnoteIgnore,
    canon_root: &Path,
    raw_path: &str,
    hint_is_dir: bool,
) -> bool {
    let Some((rel, trailing_slash)) = normalize_git_rel_path(raw_path) else {
        return true;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    let candidate = canon_root.join(&rel);
    let is_dir = hint_is_dir || trailing_slash || candidate.is_dir();
    if ignore.ignores(&candidate, is_dir) {
        return true;
    }
    if !is_dir && !candidate.exists() && ignore.ignores(&candidate, true) {
        return true;
    }
    #[cfg(windows)]
    {
        let mut alt = PathBuf::new();
        let mut changed = false;
        for seg in rel.components() {
            let s = seg.as_os_str().to_string_lossy();
            let stripped = s
                .split(':')
                .next()
                .unwrap_or(&s)
                .trim_end_matches(['.', ' ']);
            if stripped.len() != s.len() {
                changed = true;
            }
            if !stripped.is_empty() {
                alt.push(stripped);
            }
        }
        if changed && !alt.as_os_str().is_empty() {
            let alt_cand = canon_root.join(&alt);
            let alt_dir = hint_is_dir || trailing_slash || alt_cand.is_dir();
            if ignore.ignores(&alt_cand, alt_dir)
                || (!alt_dir && !alt_cand.exists() && ignore.ignores(&alt_cand, true))
            {
                return true;
            }
        }
    }
    false
}

#[cfg(feature = "code")]
fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_string();
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let src = inner.as_bytes();
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'\\' && i + 1 < src.len() {
            i += 1;
            match src[i] {
                b'n' => bytes.push(b'\n'),
                b'r' => bytes.push(b'\r'),
                b't' => bytes.push(b'\t'),
                b'\\' => bytes.push(b'\\'),
                b'"' => bytes.push(b'"'),
                b'a' => bytes.push(0x07),
                b'b' => bytes.push(0x08),
                b'f' => bytes.push(0x0c),
                b'v' => bytes.push(0x0b),
                d @ b'0'..=b'7' => {
                    let mut val = (d - b'0') as u16;
                    for _ in 0..2 {
                        if i + 1 < src.len() && (b'0'..=b'7').contains(&src[i + 1]) {
                            i += 1;
                            val = val * 8 + (src[i] - b'0') as u16;
                        } else {
                            break;
                        }
                    }
                    bytes.push(val as u8);
                }
                other => bytes.push(other),
            }
        } else {
            bytes.push(src[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(feature = "code")]
fn take_quoted_token(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            return Some((&s[..=i], &s[i + 1..]));
        }
        i += 1;
    }
    None
}

#[cfg(feature = "code")]
fn expand_git_rename(spec: &str) -> Vec<String> {
    let s = spec.trim();
    if let Some(open) = s.find('{')
        && let Some(rel_close) = s[open + 1..].find('}')
    {
        let close = open + 1 + rel_close;
        let inner = &s[open + 1..close];
        if let Some((old, new)) = inner.split_once(" => ") {
            let prefix = &s[..open];
            let suffix = &s[close + 1..];
            let clean = |p: String| p.replace("//", "/");
            return vec![
                clean(format!("{prefix}{old}{suffix}")),
                clean(format!("{prefix}{new}{suffix}")),
            ];
        }
    }
    if let Some((old, new)) = s.split_once(" => ") {
        return vec![unquote_git_path(old), unquote_git_path(new)];
    }
    vec![unquote_git_path(s)]
}

#[cfg(feature = "code")]
fn strip_diff_ab_prefix(raw: &str) -> String {
    let unquoted = unquote_git_path(raw.split('\t').next().unwrap_or(raw));
    if unquoted == "/dev/null" {
        return String::new();
    }
    unquoted
        .strip_prefix("a/")
        .or_else(|| unquoted.strip_prefix("b/"))
        .unwrap_or(&unquoted)
        .to_string()
}

#[cfg(feature = "code")]
fn push_diff_git_header_paths(rest: &str, out: &mut Vec<String>) {
    let rest = rest.trim();
    if let Some((first, tail)) = take_quoted_token(rest) {
        out.push(strip_diff_ab_prefix(first));
        let tail = tail.trim_start();
        if let Some((second, _)) = take_quoted_token(tail) {
            out.push(strip_diff_ab_prefix(second));
        } else if !tail.is_empty() {
            out.push(strip_diff_ab_prefix(tail));
        }
        return;
    }
    if let Some((old, tail)) = rest.split_once(" \"b/") {
        out.push(strip_diff_ab_prefix(old));
        let quoted = format!("\"b/{tail}");
        out.push(strip_diff_ab_prefix(&quoted));
        return;
    }
    if let Some((old, new)) = rest.split_once(" b/") {
        out.push(strip_diff_ab_prefix(old));
        out.push(strip_diff_ab_prefix(new));
        return;
    }
    out.push(strip_diff_ab_prefix(rest));
}

#[cfg(feature = "code")]
fn is_commit_header_line(line: &str) -> bool {
    line.strip_prefix("commit ").is_some_and(|rest| {
        rest.split_whitespace()
            .next()
            .is_some_and(|h| h.len() >= 7 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

#[cfg(feature = "code")]
fn is_stat_summary_line(line: &str) -> bool {
    let t = line.trim();
    t.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && (t.contains(" file changed") || t.contains(" files changed"))
}

#[cfg(feature = "code")]
fn is_git_status_code(code: &str) -> bool {
    matches!(code, "A" | "M" | "D" | "T" | "U" | "X" | "B")
        || code
            .strip_prefix(['R', 'C'])
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(feature = "code")]
fn status_paths_ignored(
    raw: &str,
    canon_root: &Path,
    ignore: &mut crate::grep::FootnoteIgnore,
) -> bool {
    let s = raw.trim();
    if let Some((first, tail)) = take_quoted_token(s) {
        let p1 = unquote_git_path(first);
        if is_git_path_ignored(ignore, canon_root, &p1, false) {
            return true;
        }
        if let Some(after_arrow) = tail.trim_start().strip_prefix("->") {
            let p2 = unquote_git_path(after_arrow);
            if is_git_path_ignored(ignore, canon_root, &p2, false) {
                return true;
            }
        }
        return false;
    }
    if let Some((old, new)) = s.split_once(" -> ") {
        let p1 = unquote_git_path(old);
        let p2 = unquote_git_path(new);
        return is_git_path_ignored(ignore, canon_root, &p1, false)
            || is_git_path_ignored(ignore, canon_root, &p2, false);
    }
    let p = unquote_git_path(s);
    is_git_path_ignored(ignore, canon_root, &p, false)
}

#[cfg(feature = "code")]
fn filter_git_output(
    canon_root: &Path,
    sub: &str,
    flags: &[&str],
    text: &str,
    ignore: &mut crate::grep::FootnoteIgnore,
) -> String {
    if !matches!(sub, "status" | "ls-files" | "diff" | "show" | "log") || text.is_empty() {
        return text.to_string();
    }
    let ends_with_nl = text.ends_with('\n');
    let mut out: Vec<&str> = Vec::new();

    if sub == "ls-files" {
        let has_tab_prefix = flags
            .iter()
            .any(|f| matches!(*f, "-s" | "--stage" | "-u" | "--unmerged"));
        for line in text.lines() {
            let raw_path = if has_tab_prefix {
                line.split_once('\t').map_or(line, |(_, p)| p)
            } else {
                line
            };
            let path = unquote_git_path(raw_path);
            if !path.is_empty() && is_git_path_ignored(ignore, canon_root, &path, false) {
                continue;
            }
            out.push(line);
        }
    } else if sub == "status" {
        let short = flags
            .iter()
            .any(|f| matches!(*f, "-s" | "--short" | "--porcelain"));
        const LONG_PREFIXES: &[&str] = &[
            "modified:",
            "new file:",
            "deleted:",
            "typechange:",
            "renamed:",
            "copied:",
            "both modified:",
            "both added:",
            "both deleted:",
            "deleted by us:",
            "deleted by them:",
            "added by us:",
            "added by them:",
        ];
        for line in text.lines() {
            if short {
                if line.starts_with("## ") {
                    out.push(line);
                    continue;
                }
                if line.len() > 3
                    && line.as_bytes().get(2) == Some(&b' ')
                    && status_paths_ignored(&line[3..], canon_root, ignore)
                {
                    continue;
                }
                out.push(line);
                continue;
            }
            if let Some(rest) = line.strip_prefix('\t') {
                let target = LONG_PREFIXES
                    .iter()
                    .find_map(|pfx| rest.strip_prefix(pfx))
                    .unwrap_or(rest);
                if status_paths_ignored(target, canon_root, ignore) {
                    continue;
                }
            }
            out.push(line);
        }
    } else {
        let has_graph = sub == "log" && flags.contains(&"--graph");
        let has_oneline = sub == "log" && flags.contains(&"--oneline");
        let has_name_only = flags.contains(&"--name-only");
        let has_name_status = flags.contains(&"--name-status");
        let has_numstat = flags.contains(&"--numstat");
        let has_stat = flags.contains(&"--stat");
        let has_summary = flags.contains(&"--summary");
        fn strip_graph(s: &str, has_graph: bool) -> &str {
            if has_graph {
                s.trim_start_matches(['*', '|', '/', '\\', '_', ' '])
            } else {
                s
            }
        }

        let mut in_diff = false;
        let mut in_hunk = false;
        let mut diff_lines: Vec<&str> = Vec::new();
        let mut diff_paths: Vec<String> = Vec::new();
        let mut dropped_stat = false;

        fn flush_diff<'a>(
            out: &mut Vec<&'a str>,
            diff_lines: &mut Vec<&'a str>,
            diff_paths: &mut Vec<String>,
            canon_root: &Path,
            ignore: &mut crate::grep::FootnoteIgnore,
        ) {
            let blocked = diff_paths
                .iter()
                .filter(|p| !p.is_empty())
                .any(|p| is_git_path_ignored(ignore, canon_root, p, false));
            if !blocked {
                out.append(diff_lines);
            } else {
                diff_lines.clear();
            }
            diff_paths.clear();
        }

        for line in text.lines() {
            let logical = strip_graph(line, has_graph);
            let is_diff_start = logical.starts_with("diff --git ")
                || logical.starts_with("diff --cc ")
                || logical.starts_with("diff --combined ");
            if is_diff_start {
                if in_diff {
                    flush_diff(
                        &mut out,
                        &mut diff_lines,
                        &mut diff_paths,
                        canon_root,
                        ignore,
                    );
                }
                in_diff = true;
                in_hunk = false;
                if let Some(rest) = logical.strip_prefix("diff --git ") {
                    push_diff_git_header_paths(rest, &mut diff_paths);
                } else if let Some(rest) = logical
                    .strip_prefix("diff --cc ")
                    .or_else(|| logical.strip_prefix("diff --combined "))
                {
                    diff_paths.push(unquote_git_path(rest));
                }
                diff_lines.push(line);
                continue;
            }
            if is_commit_header_line(logical) {
                if in_diff {
                    flush_diff(
                        &mut out,
                        &mut diff_lines,
                        &mut diff_paths,
                        canon_root,
                        ignore,
                    );
                    in_diff = false;
                    in_hunk = false;
                }
                dropped_stat = false;
                out.push(line);
                continue;
            }
            if in_diff {
                if !in_hunk {
                    if logical.starts_with("@@ ") || logical.starts_with("@@@ ") {
                        in_hunk = true;
                    } else if let Some(p) = logical
                        .strip_prefix("rename from ")
                        .or_else(|| logical.strip_prefix("rename to "))
                        .or_else(|| logical.strip_prefix("copy from "))
                        .or_else(|| logical.strip_prefix("copy to "))
                    {
                        diff_paths.push(unquote_git_path(p));
                    } else if let Some(p) = logical
                        .strip_prefix("--- ")
                        .or_else(|| logical.strip_prefix("+++ "))
                    {
                        diff_paths.push(strip_diff_ab_prefix(p));
                    } else if let Some(rest) = logical
                        .strip_prefix("Binary files ")
                        .and_then(|s| s.strip_suffix(" differ"))
                        && let Some((old, new)) = rest.split_once(" and ")
                    {
                        diff_paths.push(strip_diff_ab_prefix(old));
                        diff_paths.push(strip_diff_ab_prefix(new));
                    }
                }
                diff_lines.push(line);
                continue;
            }

            if has_stat && is_stat_summary_line(logical) {
                if dropped_stat {
                    dropped_stat = false;
                    continue;
                }
                out.push(line);
                continue;
            }
            if has_stat
                && logical.starts_with(' ')
                && let Some((left, _)) = logical.split_once(" | ")
            {
                let cleaned = left.trim();
                let cleaned = cleaned.strip_prefix(".../").unwrap_or(cleaned);
                if expand_git_rename(cleaned)
                    .iter()
                    .any(|p| is_git_path_ignored(ignore, canon_root, p, false))
                {
                    dropped_stat = true;
                    continue;
                }
                out.push(line);
                continue;
            }
            if has_summary {
                let t = logical.trim_start();
                let summary_paths = if let Some(rest) = t
                    .strip_prefix("create mode ")
                    .or_else(|| t.strip_prefix("delete mode "))
                {
                    rest.split_once(' ').map(|(_, p)| vec![unquote_git_path(p)])
                } else if let Some(rest) = t.strip_prefix("mode change ") {
                    let parts: Vec<&str> = rest.splitn(4, ' ').collect();
                    parts.get(3).map(|p| vec![unquote_git_path(p)])
                } else if let Some(rest) = t
                    .strip_prefix("rename ")
                    .or_else(|| t.strip_prefix("copy "))
                {
                    let spec = rest
                        .rsplit_once(" (")
                        .filter(|(_, pct)| pct.ends_with("%)"))
                        .map_or(rest, |(s, _)| s);
                    Some(expand_git_rename(spec))
                } else {
                    None
                };
                if let Some(paths) = summary_paths {
                    if paths
                        .iter()
                        .any(|p| is_git_path_ignored(ignore, canon_root, p, false))
                    {
                        continue;
                    }
                    out.push(line);
                    continue;
                }
            }
            if has_numstat {
                let parts: Vec<&str> = logical.split('\t').collect();
                let is_num_or_dash =
                    |v: &str| v == "-" || (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
                if parts.len() == 3 && is_num_or_dash(parts[0]) && is_num_or_dash(parts[1]) {
                    if expand_git_rename(parts[2])
                        .iter()
                        .any(|p| is_git_path_ignored(ignore, canon_root, p, false))
                    {
                        continue;
                    }
                    out.push(line);
                    continue;
                }
            }
            if has_name_status {
                let parts: Vec<&str> = logical.split('\t').collect();
                if parts.len() >= 2 && is_git_status_code(parts[0]) {
                    if parts[1..]
                        .iter()
                        .map(|p| unquote_git_path(p))
                        .any(|p| is_git_path_ignored(ignore, canon_root, &p, false))
                    {
                        continue;
                    }
                    out.push(line);
                    continue;
                }
            }
            if has_name_only {
                let trimmed = logical.trim();
                let is_meta = trimmed.is_empty()
                    || (sub != "diff"
                        && (logical.starts_with("    ")
                            || [
                                "Merge:",
                                "Author:",
                                "AuthorDate:",
                                "Commit:",
                                "CommitDate:",
                                "Date:",
                            ]
                            .iter()
                            .any(|p| logical.starts_with(p))
                            || (has_oneline
                                && trimmed.split_once(' ').is_some_and(|(h, _)| {
                                    h.len() >= 7 && h.bytes().all(|b| b.is_ascii_hexdigit())
                                }))));
                if !is_meta {
                    let path = unquote_git_path(trimmed);
                    if is_git_path_ignored(ignore, canon_root, &path, false) {
                        continue;
                    }
                }
            }
            out.push(line);
        }
        if in_diff {
            flush_diff(
                &mut out,
                &mut diff_lines,
                &mut diff_paths,
                canon_root,
                ignore,
            );
        }
    }

    if out.is_empty() {
        return String::new();
    }
    let mut joined = out.join("\n");
    if ends_with_nl {
        joined.push('\n');
    }
    joined
}

#[cfg(feature = "code")]
fn validate_git_pathspec(
    canon_root: &Path,
    tok: &str,
    ignore: &mut crate::grep::FootnoteIgnore,
) -> Result<()> {
    if tok.is_empty()
        || tok.chars().any(char::is_control)
        || tok.starts_with(':')
        || is_outside_git_path_arg(tok)
    {
        bail!("git: disallowed pathspec outside repository: {tok}");
    }
    let path = tok.split_once(':').map_or(tok, |(_, path)| path);
    if is_outside_git_path_arg(path) {
        bail!("git: disallowed pathspec outside repository: {tok}");
    }
    if is_git_path_ignored(ignore, canon_root, path, false) {
        bail!("git: disallowed path matching .footnoteignore: {tok}");
    }
    let candidate = canon_root.join(path);
    footnote_core::no_links(&candidate)?;
    Ok(())
}

#[cfg(feature = "code")]
fn run_git_readonly(canon_root: &Path, raw_args: &str) -> Result<String> {
    const ALLOWED_SUBCOMMANDS: &[&str] = &[
        "status",
        "branch",
        "log",
        "diff",
        "show",
        "rev-parse",
        "ls-files",
        "describe",
        "tag",
    ];
    let tokens: Vec<&str> = raw_args.split_whitespace().collect();
    let Some(&sub) = tokens.first() else {
        bail!("git: requires a read-only subcommand");
    };
    if !ALLOWED_SUBCOMMANDS.contains(&sub) {
        bail!("git:{sub} is not an allowed read-only subcommand");
    }
    if matches!(sub, "branch" | "tag") {
        validate_readonly_branch_or_tag(sub, &tokens[1..])?;
    }
    let mut ignore = crate::grep::FootnoteIgnore::with_root(canon_root.to_path_buf());
    let mut after_sep = false;
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok == "--" && !after_sep {
            after_sep = true;
            i += 1;
            continue;
        }
        if !after_sep && tok.starts_with('-') {
            if matches!(sub, "branch" | "tag") {
                i += 1;
                continue;
            }
            let standalone: &[&str] = match sub {
                "status" => &["--short", "-s", "-b", "--branch", "--porcelain"],
                "log" => &[
                    "--oneline",
                    "--stat",
                    "--name-only",
                    "--name-status",
                    "-p",
                    "--patch",
                    "--no-merges",
                    "--merges",
                    "--first-parent",
                    "--graph",
                    "--decorate",
                    "--all",
                ],
                "diff" => &[
                    "--stat",
                    "--name-only",
                    "--name-status",
                    "--cached",
                    "--staged",
                    "--shortstat",
                    "--numstat",
                    "--summary",
                    "--word-diff",
                ],
                "show" => &["--stat", "--name-only", "--name-status", "--no-patch", "-s"],
                "rev-parse" => &[
                    "--short",
                    "--abbrev-ref",
                    "--verify",
                    "--is-inside-work-tree",
                    "--show-toplevel",
                    "--show-prefix",
                    "--git-common-dir",
                ],
                "ls-files" => &[
                    "--cached",
                    "-c",
                    "--modified",
                    "-m",
                    "--others",
                    "-o",
                    "--exclude-standard",
                    "--deleted",
                    "-d",
                    "--stage",
                    "-s",
                    "--unmerged",
                    "-u",
                ],
                "describe" => &[
                    "--all",
                    "--tags",
                    "--contains",
                    "--always",
                    "--long",
                    "--first-parent",
                    "--exact-match",
                    "--abbrev=0",
                ],
                _ => &[],
            };
            let numeric = |v: &str| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit());
            if sub == "log" && matches!(tok, "-n" | "--max-count") {
                i += 1;
                if i >= tokens.len() || !numeric(tokens[i]) {
                    bail!("git:{sub} disallowed flag value for {tok}");
                }
            } else {
                let valid = standalone.contains(&tok)
                    || (sub == "log" && tok.strip_prefix("-n").is_some_and(numeric))
                    || (sub == "log" && tok.strip_prefix('-').is_some_and(numeric))
                    || (sub == "log" && tok.strip_prefix("--max-count=").is_some_and(numeric))
                    || (sub == "diff" && tok.strip_prefix("-U").is_some_and(numeric))
                    || (sub == "diff" && tok.strip_prefix("--unified=").is_some_and(numeric))
                    || (matches!(sub, "log" | "show")
                        && ["--format=", "--pretty="]
                            .iter()
                            .any(|p| tok.starts_with(p)))
                    || (sub == "log"
                        && ["--since=", "--until=", "--author=", "--grep="]
                            .iter()
                            .any(|p| tok.starts_with(p)));
                if !valid {
                    bail!("git:{sub} disallowed flag {tok}");
                }
            }
        } else {
            validate_git_pathspec(canon_root, tok, &mut ignore)?;
        }
        i += 1;
    }
    if matches!(sub, "status" | "diff") {
        let untrusted = crate::git_query::has_untrusted_filter(|cfg_args| {
            let cmd = footnote_core::git_command(canon_root).ok()?;
            crate::git_query::run_git_command(cmd, cfg_args, std::time::Duration::from_secs(3))
        });
        if untrusted {
            bail!("git:{sub} refused in repository with custom git filter.* driver");
        }
    }
    let mut args = vec!["--no-pager", sub];
    if matches!(sub, "diff" | "show" | "log") {
        args.push("--no-ext-diff");
        args.push("--no-textconv");
    }
    args.extend_from_slice(&tokens[1..]);
    let cmd = footnote_core::git_command(canon_root).context("failed to configure git")?;
    let Some((_code, text)) =
        crate::git_query::run_git_command(cmd, &args, std::time::Duration::from_secs(3))
    else {
        bail!("git:{sub} failed or timed out after 3s");
    };
    Ok(filter_git_output(
        canon_root,
        sub,
        &tokens[1..],
        &text,
        &mut ignore,
    ))
}

#[cfg(feature = "code")]
fn code_search(root: &Path, patterns: &[String], limit_per_pattern: usize) -> Result<Value> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    code_search_with(root, patterns, limit_per_pattern, threads, 64).map(|(v, _)| v)
}

/// Files whose contents were read, so tests can count work instead of timing it.
#[cfg(feature = "code")]
type FilesRead = usize;

#[cfg(feature = "code")]
const MAX_SEARCH_FILE_BYTES: u64 = 1_048_576;

#[cfg(feature = "code")]
const MAX_SEARCH_FILES: usize = 50_000;

#[cfg(feature = "code")]
const MAX_SEARCH_DURATION: std::time::Duration = std::time::Duration::from_secs(10);

/// One file's regex hits per pattern index, each capped at `max` (the most the merge can ever keep).
#[cfg(feature = "code")]
fn scan_file_hits(
    path: &Path,
    res: &[Option<&regex::Regex>],
    max: usize,
    read: &std::sync::atomic::AtomicUsize,
) -> Vec<Vec<(usize, String)>> {
    use std::io::Read as _;
    const SCAN_NONE: Vec<(usize, String)> = Vec::new();
    let mut hits = vec![SCAN_NONE; res.len()];
    if footnote_core::is_link(path)
        || !std::fs::symlink_metadata(path)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
    {
        return hits;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return hits;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_SEARCH_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_SEARCH_FILE_BYTES
    {
        return hits;
    }
    read.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return hits;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return hits;
    };
    for (idx, re) in res.iter().enumerate() {
        let Some(re) = re else { continue };
        for (line_no, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let trimmed = line.trim();
                let snippet = if trimmed.len() > 160 {
                    let end = trimmed.floor_char_boundary(160);
                    format!("{}...", &trimmed[..end])
                } else {
                    trimmed.to_string()
                };
                hits[idx].push((line_no + 1, snippet));
                if hits[idx].len() >= max {
                    break;
                }
            }
        }
    }
    hits
}

/// Walk order is fixed by one sequential walker. Files are read and matched in chunks of `chunk` on `threads`
/// threads, then merged in walk order, so the output equals a one-file-at-a-time search (`threads = 1`, `chunk = 1`).
#[cfg(feature = "code")]
fn code_search_with(
    root: &Path,
    patterns: &[String],
    limit_per_pattern: usize,
    threads: usize,
    chunk: usize,
) -> Result<(Value, FilesRead)> {
    code_search_with_limits(
        root,
        patterns,
        limit_per_pattern,
        threads,
        chunk,
        MAX_SEARCH_FILES,
        std::time::Instant::now() + MAX_SEARCH_DURATION,
    )
}

#[cfg(feature = "code")]
fn code_search_with_limits(
    root: &Path,
    patterns: &[String],
    limit_per_pattern: usize,
    threads: usize,
    chunk: usize,
    max_files: usize,
    deadline: std::time::Instant,
) -> Result<(Value, FilesRead)> {
    const SEARCH_MAX_BYTES: usize = 8_400;
    const MAX_FILE_BYTES: u64 = 1_048_576;
    let files_read = std::sync::atomic::AtomicUsize::new(0);
    let canon_root = std::fs::canonicalize(root)
        .with_context(|| format!("cannot canonicalize {}", root.display()))?;
    let max_matches = limit_per_pattern.min(50);

    enum SearchKind<'a> {
        Regex(&'a str, regex::Regex),
        Glob(&'a str, regex::Regex),
        Git(&'a str, &'a str),
    }

    let mut kinds = Vec::with_capacity(patterns.len());
    let mut needs_walk = false;
    let mut needs_read = false;
    for pat in patterns {
        if let Some(g) = pat.strip_prefix("glob:") {
            needs_walk = true;
            kinds.push(SearchKind::Glob(pat.as_str(), glob_to_regex(g)?));
        } else if let Some(g) = pat.strip_prefix("git:") {
            kinds.push(SearchKind::Git(pat.as_str(), g));
        } else {
            needs_walk = true;
            needs_read = true;
            let re = regex::RegexBuilder::new(pat)
                .size_limit(256 * 1024)
                .dfa_size_limit(256 * 1024)
                .build()
                .with_context(|| format!("invalid search regex: {pat}"))?;
            kinds.push(SearchKind::Regex(pat.as_str(), re));
        }
    }

    let mut per_pat_matches: Vec<Vec<(String, usize, String)>> = vec![Vec::new(); kinds.len()];
    let walked_full =
        |kinds: &[SearchKind<'_>], found: &[Vec<(String, usize, String)>], max: usize| {
            kinds.iter().zip(found).all(|(k, f)| match k {
                SearchKind::Git(..) => true,
                _ => f.len() >= max,
            })
        };
    let mut per_pat_git: Vec<Option<String>> = vec![None; kinds.len()];

    for (idx, kind) in kinds.iter().enumerate() {
        if let SearchKind::Git(_, args) = kind {
            per_pat_git[idx] = Some(run_git_readonly(&canon_root, args)?);
        }
    }

    let mut walk_truncated = false;
    let timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if needs_walk && std::time::Instant::now() >= deadline {
        timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
        walk_truncated = true;
    } else if needs_walk {
        let mut files_walked = 0usize;
        let walk_timed_out = std::sync::Arc::clone(&timed_out);
        let walk_ignore =
            std::sync::Mutex::new(crate::grep::FootnoteIgnore::with_root(canon_root.clone()));
        let walker = ignore::WalkBuilder::new(&canon_root)
            .follow_links(false)
            .hidden(false)
            .filter_entry(move |e| {
                if std::time::Instant::now() >= deadline {
                    walk_timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
                    return false;
                }
                if e.depth() == 0 {
                    return true;
                }
                let p = e.path();
                if p.components().any(|c| is_git_component(c.as_os_str())) {
                    return false;
                }
                if footnote_core::is_link(p) {
                    return false;
                }
                let is_dir = e.file_type().is_some_and(|ft| ft.is_dir());
                !walk_ignore
                    .lock()
                    .map(|mut ig| ig.ignores(p, is_dir))
                    .unwrap_or(true)
            })
            .build()
            .flatten();
        let regexes: Vec<Option<&regex::Regex>> = kinds
            .iter()
            .map(|k| match k {
                SearchKind::Regex(_, re) => Some(re),
                _ => None,
            })
            .collect();
        let chunk = chunk.max(1);
        let threads = threads.max(1);
        let mut files = walker.filter_map(|entry| {
            let path = entry.path();
            if !entry.file_type().is_some_and(|ft| ft.is_file()) || footnote_core::is_link(path) {
                return None;
            }
            // The walk starts at the canonical root, skips links and applies the ignore rules to this same path in
            // `filter_entry`, so the entry's path is already canonical and checked: no second canonicalize or ignore pass.
            let rel = path
                .strip_prefix(&canon_root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let readable = needs_read && entry.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES);
            Some((rel, entry.into_path(), readable))
        });
        'walk: loop {
            if timed_out.load(std::sync::atomic::Ordering::Relaxed)
                || std::time::Instant::now() >= deadline
            {
                timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
                walk_truncated = true;
                break;
            }
            let remaining = max_files.saturating_sub(files_walked);
            if remaining == 0 {
                if files.next().is_some() || timed_out.load(std::sync::atomic::Ordering::Relaxed) {
                    walk_truncated = true;
                }
                break;
            }
            let batch: Vec<_> = files.by_ref().take(chunk.min(remaining)).collect();
            if timed_out.load(std::sync::atomic::Ordering::Relaxed) {
                walk_truncated = true;
                break;
            }
            if batch.is_empty() {
                break;
            }
            files_walked = files_walked.saturating_add(batch.len());
            // Read and match in parallel; the hits are independent of other files and capped at `max_matches`.
            let scan = |(_, path, readable): &(String, PathBuf, bool)| {
                if timed_out.load(std::sync::atomic::Ordering::Relaxed)
                    || std::time::Instant::now() >= deadline
                {
                    timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
                    return None;
                }
                Some(if *readable {
                    scan_file_hits(path, &regexes, max_matches, &files_read)
                } else {
                    Vec::new()
                })
            };
            type FileHits = Vec<Vec<(usize, String)>>;
            let hits: Vec<Option<FileHits>> = if threads == 1 || batch.len() == 1 {
                batch.iter().map(scan).collect()
            } else {
                let per = batch.len().div_ceil(threads);
                std::thread::scope(|scope| {
                    let handles: Vec<_> = batch
                        .chunks(per)
                        .map(|part| scope.spawn(|| part.iter().map(scan).collect::<Vec<_>>()))
                        .collect();
                    handles
                        .into_iter()
                        .flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                        .collect()
                })
            };
            // Merge in walk order, with the same per-file steps and cut-off as a sequential search.
            for ((rel, _, _), maybe_hits) in batch.iter().zip(hits) {
                let Some(file_hits) = maybe_hits else {
                    walk_truncated = true;
                    break 'walk;
                };
                for (idx, kind) in kinds.iter().enumerate() {
                    if let SearchKind::Glob(_, re) = kind
                        && per_pat_matches[idx].len() < max_matches
                        && re.is_match(rel)
                    {
                        per_pat_matches[idx].push((rel.clone(), 0, String::new()));
                    }
                }
                // Every walked pattern is full: later files could only be discarded, so the result is already final.
                if walked_full(&kinds, &per_pat_matches, max_matches) {
                    break 'walk;
                }
                for (idx, hit) in file_hits.into_iter().enumerate() {
                    for (line_no, snippet) in hit {
                        if per_pat_matches[idx].len() >= max_matches {
                            break;
                        }
                        per_pat_matches[idx].push((rel.clone(), line_no, snippet));
                    }
                }
            }
            if timed_out.load(std::sync::atomic::Ordering::Relaxed) {
                walk_truncated = true;
                break;
            }
        }
    }

    let mut sections: Vec<String> = Vec::with_capacity(kinds.len());
    for (idx, kind) in kinds.iter().enumerate() {
        let pat = match kind {
            SearchKind::Regex(p, _) | SearchKind::Glob(p, _) | SearchKind::Git(p, _) => *p,
        };
        let mut sec = format!("=== {pat} ===\n");
        if let Some(git_out) = &per_pat_git[idx] {
            sec.push_str(git_out);
            if !sec.ends_with('\n') {
                sec.push('\n');
            }
        } else {
            let mut last_file = String::new();
            for (file, line_no, snippet) in &per_pat_matches[idx] {
                if *line_no == 0 {
                    sec.push_str(file);
                    sec.push('\n');
                } else {
                    if file != &last_file {
                        sec.push_str(file);
                        sec.push('\n');
                        last_file = file.clone();
                    }
                    sec.push_str(&format!("  {line_no} {snippet}\n"));
                }
            }
        }
        sections.push(sec);
    }

    let mut value = pack_search_sections(sections, SEARCH_MAX_BYTES);
    if walk_truncated {
        value["truncated"] = json!(true);
    }
    Ok((value, files_read.load(std::sync::atomic::Ordering::Relaxed)))
}

#[cfg(feature = "code")]
fn pack_search_sections(sections: Vec<String>, max_bytes: usize) -> Value {
    const SEARCH_ENVELOPE_BYTES: usize = 44;
    const TRUNC_SUFFIX: &str = "\n... [truncated]\n";
    let suffix_json_len = json_inner_len(TRUNC_SUFFIX);
    let lens: Vec<usize> = sections.iter().map(|s| json_inner_len(s)).collect();
    let budgets =
        compute_water_fill_budgets(&lens, max_bytes.saturating_sub(SEARCH_ENVELOPE_BYTES));
    let mut out = String::new();
    let mut truncated = false;
    for (i, sec) in sections.into_iter().enumerate() {
        let budget = budgets[i];
        if lens[i] <= budget {
            out.push_str(&sec);
        } else {
            truncated = true;
            if budget >= suffix_json_len {
                let keep = truncate_utf8_for_json(&sec, budget - suffix_json_len);
                out.push_str(keep);
                out.push_str(TRUNC_SUFFIX);
            }
        }
    }
    json!({
        "op": "search",
        "text": out,
        "truncated": truncated,
    })
}

#[cfg(feature = "code")]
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
#[cfg(feature = "code")]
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

#[cfg(feature = "code")]
fn related_has_hits(related: &Value) -> bool {
    related["memory"].as_array().is_some_and(|a| !a.is_empty())
        || related["library"].as_array().is_some_and(|a| !a.is_empty())
}

/// Attach non-empty `related` context to `v` while trimming `library` then `memory` hits if needed
/// so the serialized response stays within `max_bytes` (`MAX_RESPONSE`). Returns the serialized size
/// of `v` once `related` is attached (`None` when nothing was attached), measured without
/// re-serializing the whole response: `v` once, then only `related` per trim step.
#[cfg(feature = "code")]
fn attach_bounded_related(v: &mut Value, mut related: Value, max_bytes: usize) -> Option<usize> {
    if !related.is_object() || !related_has_hits(&related) {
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
        if !related_has_hits(&related) {
            return None;
        }
    }
}

#[cfg(feature = "code")]
fn graph_root_in(c: &Connection) -> Option<String> {
    c.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0))
        .ok()
}

#[cfg(all(feature = "code", feature = "memory"))]
fn normalized_project(name: &str) -> String {
    crate::memory::normalize_scope(name)
}

#[cfg(all(feature = "code", not(feature = "memory")))]
fn normalized_project(name: &str) -> String {
    let s = name.trim().to_lowercase();
    if s == "user" { "global".into() } else { s }
}

#[cfg(all(feature = "code", feature = "memory"))]
fn project_of_graph_root(root: &str) -> String {
    normalized_project(&crate::hook::project_of(root))
}

#[cfg(all(feature = "code", not(feature = "memory")))]
fn project_of_graph_root(root: &str) -> String {
    let name = Path::new(root)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    normalized_project(&name)
}

#[cfg(feature = "code")]
fn graph_has_file_in(c: &Connection, norm_path: &str) -> bool {
    c.query_row(
        "SELECT count(*) > 0 FROM files WHERE path = ?1",
        [norm_path],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

#[cfg(feature = "code")]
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

#[cfg(feature = "code")]
pub(super) fn joined_code(
    state: &Path,
    #[cfg(feature = "memory")] mem_conn: Option<&Connection>,
    #[cfg(not(feature = "memory"))] mem_conn: Option<&()>,
    query: &str,
    limit: usize,
    project: Option<&str>,
) -> Result<Value> {
    let Some(want) = project.map(normalized_project).filter(|p| !p.is_empty()) else {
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
        let block_name = block_of_path(&norm_path);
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
                    let title = format!(
                        "{} {}",
                        truncate_chars(s["kind"].as_str().unwrap_or(""), 20),
                        truncate_chars(sym_name, 200)
                    );
                    let detail = format!("{norm_path}:{line}");
                    if !seen_results.insert((title.clone(), detail.clone())) {
                        continue;
                    }
                    let (mem_ids, _) =
                        code_cross_links(mem_conn, &[&norm_path, sym_name], effective_scope, limit);
                    results.push(json!({
                        "title": title,
                        "detail": detail,
                        "snippet": truncate_chars(s["signature"].as_str().unwrap_or(""), 300),
                        "block": block_name,
                        "links": {"memory_ids": mem_ids, "block": block_name},
                    }));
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
                let block_name = block_of_path(path_str);
                let line = s["lines"][0].as_i64().unwrap_or(0);
                let title = format!(
                    "{} {}",
                    truncate_chars(s["kind"].as_str().unwrap_or(""), 20),
                    truncate_chars(sym_name, 200)
                );
                let detail = format!("{}:{line}", truncate_chars(path_str, 400));
                if !seen_results.insert((title.clone(), detail.clone())) {
                    continue;
                }
                let (mem_ids, _) =
                    code_cross_links(mem_conn, &[path_str, sym_name], effective_scope, limit);
                results.push(json!({
                    "title": title,
                    "detail": detail,
                    "snippet": truncate_chars(sig, 300),
                    "references": s["references"],
                    "block": block_name,
                    "links": {"memory_ids": mem_ids, "block": block_name},
                }));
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

#[cfg(feature = "code")]
fn preserve_popped_edge_counts(
    val: &mut Value,
    popped_totals: std::collections::BTreeMap<(usize, &'static str), usize>,
    budget: usize,
) {
    for ((idx, edge_key), pre_total) in popped_totals {
        let (more_key, total_key) = if edge_key == "callers" {
            ("more_callers", "total_callers")
        } else {
            ("more_callees", "total_callees")
        };
        let Some(sym_count) = val["symbols"].as_array().map(Vec::len) else {
            break;
        };
        if idx >= sym_count {
            continue;
        }
        let shown = val["symbols"][idx]
            .get(edge_key)
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if pre_total <= shown {
            continue;
        }
        val["symbols"][idx][more_key] = json!(true);
        val["symbols"][idx][total_key] = json!(pre_total);
        let mut size = serialized_len(val);
        while size > budget {
            let Some(removed) = val["symbols"][idx]
                .get_mut(edge_key)
                .and_then(Value::as_array_mut)
                .and_then(pop_sized)
            else {
                if let Some(obj) = val["symbols"][idx].as_object_mut() {
                    obj.remove(more_key);
                    obj.remove(total_key);
                }
                break;
            };
            size -= removed;
        }
    }
}

#[cfg(feature = "code")]
fn trim_read_value_to_budget(val: &mut Value, budget: usize) -> bool {
    if serialized_len(val) <= budget {
        return false;
    }
    let mut trimmed = false;
    if let Some(obj) = val.as_object_mut()
        && obj.remove("graph").is_some()
    {
        val["truncated"] = json!(true);
        trimmed = true;
    }
    if serialized_len(val) <= budget {
        return trimmed;
    }

    for key in ["text", "content", "source", "body"] {
        if serialized_len(val) <= budget {
            break;
        }
        if let Some(orig) = val.get(key).and_then(Value::as_str).map(str::to_string) {
            if orig.is_empty() {
                continue;
            }
            let prev_truncated = val.get("truncated").cloned();
            val["truncated"] = json!(true);
            let cur = serialized_len(val);
            let excess = cur.saturating_sub(budget);
            let orig_jlen = json_inner_len(&orig);
            let target_jlen = orig_jlen.saturating_sub(excess);
            let replacement = if target_jlen >= 3 {
                format!("{}...", truncate_utf8_for_json(&orig, target_jlen - 3))
            } else {
                String::new()
            };
            if replacement != orig {
                val[key] = json!(replacement);
                trimmed = true;
            } else if let Some(prev) = prev_truncated {
                val["truncated"] = prev;
            } else if let Some(obj) = val.as_object_mut() {
                obj.remove("truncated");
            }
        }
    }

    if serialized_len(val) > budget
        && let Some(symbols) = val.get_mut("symbols").and_then(Value::as_array_mut)
    {
        for sym in symbols.iter_mut() {
            if let Some(callers) = sym.get_mut("callers").and_then(Value::as_array_mut) {
                for caller in callers.iter_mut() {
                    if let Some(obj) = caller.as_object_mut() {
                        let s = obj.remove("snippet").is_some();
                        let sl = obj.remove("snippet_lines").is_some();
                        if s || sl {
                            trimmed = true;
                        }
                    }
                }
            }
        }
        if trimmed {
            val["truncated"] = json!(true);
        }
    }

    let mut popped_totals: std::collections::BTreeMap<(usize, &'static str), usize> =
        std::collections::BTreeMap::new();
    if serialized_len(val) > budget
        && val
            .get("symbols")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    {
        for _pass in 0..2 {
            let cur = serialized_len(val);
            if cur <= budget {
                break;
            }
            let sym_targets: Vec<(usize, &'static str, usize)> = val["symbols"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .flat_map(|(idx, sym)| {
                    ["body", "preview"].into_iter().filter_map(move |field| {
                        sym.get(field)
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(|s| (idx, field, json_inner_len(s)))
                    })
                })
                .collect();
            if sym_targets.is_empty() {
                break;
            }
            val["truncated"] = json!(true);
            trimmed = true;
            let cur = serialized_len(val);
            if cur <= budget {
                break;
            }
            let excess = cur.saturating_sub(budget);
            let total_nested: usize = sym_targets.iter().map(|t| t.2).sum();
            let lens: Vec<usize> = sym_targets.iter().map(|t| t.2).collect();
            let new_budgets =
                compute_water_fill_budgets(&lens, total_nested.saturating_sub(excess));
            for (k, (sym_idx, field, orig_jlen)) in sym_targets.into_iter().enumerate() {
                let target_jlen = new_budgets[k];
                if orig_jlen > target_jlen
                    && let Some(orig) = val["symbols"][sym_idx][field].as_str().map(str::to_string)
                {
                    let replacement = if target_jlen >= 3 {
                        format!("{}...", truncate_utf8_for_json(&orig, target_jlen - 3))
                    } else {
                        String::new()
                    };
                    val["symbols"][sym_idx][field] = json!(replacement);
                }
            }
        }

        let mut size = serialized_len(val);
        while size > budget {
            let sym_count = val["symbols"].as_array().map_or(0, Vec::len);
            let mut popped_edge = false;
            for idx in (0..sym_count).rev() {
                for edge_key in ["guessed_callers", "callees", "callers"] {
                    let sym = &mut val["symbols"][idx];
                    let total_key = match edge_key {
                        "callers" => Some("total_callers"),
                        "callees" => Some("total_callees"),
                        _ => None,
                    };
                    let existing_total = total_key
                        .and_then(|tk| sym.get(tk))
                        .and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok());
                    let Some(arr) = sym.get_mut(edge_key).and_then(Value::as_array_mut) else {
                        continue;
                    };
                    let pre_len = arr.len();
                    if let Some(removed) = pop_sized(arr) {
                        size -= removed;
                        if total_key.is_some() {
                            popped_totals
                                .entry((idx, edge_key))
                                .or_insert_with(|| existing_total.unwrap_or(pre_len));
                        }
                        if val["truncated"] != true {
                            val["truncated"] = json!(true);
                            size = serialized_len(val);
                        }
                        trimmed = true;
                        popped_edge = true;
                        break;
                    }
                }
                if popped_edge && size <= budget {
                    break;
                }
            }
            if !popped_edge {
                break;
            }
        }
    }

    let mut dropped = usize::try_from(val.get("omitted").and_then(Value::as_u64).unwrap_or(0))
        .unwrap_or(usize::MAX);
    for key in [
        "outline", "memories", "radius", "tests", "callers", "files", "blocks", "symbols", "found",
    ] {
        if serialized_len(val) <= budget {
            break;
        }
        let mut size = serialized_len(val);
        while size > budget {
            let Some(removed) = val
                .get_mut(key)
                .and_then(Value::as_array_mut)
                .and_then(pop_sized)
            else {
                break;
            };
            let previous = dropped;
            dropped = dropped.saturating_add(1);
            trimmed = true;
            if val["truncated"] == true && val["omitted"] == previous {
                // Only the array and the counter's digits changed.
                size = size - removed - json_len(&previous) + json_len(&dropped);
                val["omitted"] = json!(dropped);
            } else {
                val["truncated"] = json!(true);
                val["omitted"] = json!(dropped);
                size = serialized_len(val);
            }
        }
    }
    if !popped_totals.is_empty() {
        preserve_popped_edge_counts(val, popped_totals, budget);
    }

    if trimmed {
        val["truncated"] = json!(true);
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "code")]
    #[test]
    fn git_allowlist_and_regex_size_regressions() {
        let root = tempfile::tempdir().unwrap();
        for sub in [
            "status",
            "branch",
            "log",
            "diff",
            "show",
            "rev-parse",
            "ls-files",
            "describe",
            "tag",
        ] {
            assert!(
                run_git_readonly(root.path(), &format!("{sub} --unknown-option")).is_err(),
                "{sub}"
            );
        }
        for sub in ["ls-files", "log", "status", "diff", "show"] {
            for arg in [
                "-X /outside/file",
                "-X/outside/file",
                "--exclude-from=/outside/file",
                "--exclude-from /outside/file",
                "--pathspec-from-file=/outside/file",
                "--pathspec-from-file /outside/file",
                "-O/outside/file",
                "-O /outside/file",
                "--output=/outside/file",
                "/outside/file",
                "-- /outside/file",
                ":(top)secret",
                "HEAD:../outside",
            ] {
                assert!(
                    run_git_readonly(root.path(), &format!("{sub} {arg}")).is_err(),
                    "{sub} {arg}"
                );
            }
        }
        assert!(code_search_with(root.path(), &["a{100000}".into()], 1, 1, 1).is_err());
    }

    #[cfg(feature = "code")]
    #[test]
    fn water_fill_budgets_protect_small_items_and_cap_large_ones() {
        let budgets = compute_water_fill_budgets(&[200, 1000, 20_000, 20_000], 8_400);
        assert_eq!(budgets[0], 200);
        assert_eq!(budgets[1], 1000);
        assert_eq!(budgets[2], 3_600);
        assert_eq!(budgets[3], 3_600);
        assert_eq!(budgets.iter().sum::<usize>(), 8_400);
    }

    #[cfg(feature = "code")]
    #[test]
    fn expand_read_targets_splits_comma_ranges() {
        let (expanded, truncated) = expand_read_targets(&[
            "src/a.rs:10-40,80-110".to_string(),
            "src/b.rs:1-20".to_string(),
        ]);
        assert!(!truncated);
        assert_eq!(
            expanded,
            vec!["src/a.rs:10-40", "src/a.rs:80-110", "src/b.rs:1-20"]
        );

        let many: Vec<String> = (1..=35).map(|i| format!("src/f{i}.rs:1-2")).collect();
        let (capped, was_truncated) = expand_read_targets(&many);
        assert_eq!(capped.len(), 30);
        assert!(was_truncated);
    }

    #[cfg(feature = "code")]
    #[test]
    fn glob_and_git_readonly_guards_work() {
        let re = glob_to_regex("src/**/*.{rs,ts}").unwrap();
        assert!(re.is_match("src/a/b.rs"));
        assert!(re.is_match("src/main.ts"));
        assert!(!re.is_match("src/main.py"));

        let dir = tempfile::tempdir().unwrap();
        assert!(run_git_readonly(dir.path(), "push origin main").is_err());
        assert!(run_git_readonly(dir.path(), "log -c core.pager=cat").is_err());
        assert!(run_git_readonly(dir.path(), "branch -D main").is_err());
        assert!(run_git_readonly(dir.path(), "branch pwn").is_err());
        assert!(run_git_readonly(dir.path(), "branch -C main pwn").is_err());
        assert!(run_git_readonly(dir.path(), "tag pwn").is_err());
        assert!(run_git_readonly(dir.path(), "tag -a v9 -m hi").is_err());
        assert!(run_git_readonly(dir.path(), "branch --color pwn").is_err());
        assert!(run_git_readonly(dir.path(), "branch --abbrev pwn").is_err());
        assert!(run_git_readonly(dir.path(), "branch --merged pwn").is_err());
        assert!(run_git_readonly(dir.path(), "tag -n pwn").is_err());
        assert!(run_git_readonly(dir.path(), "tag --color pwn").is_err());
        assert!(run_git_readonly(dir.path(), "log -C /tmp").is_err());
        assert!(run_git_readonly(dir.path(), "status --short").is_ok());

        // Verify in a real git repo that read-only queries work and mutating branch/tag refuse cleanly.
        let repo_dir = tempfile::tempdir().unwrap();
        let repo = repo_dir.path();
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["add", "README.md"],
            vec!["commit", "-q", "-m", "init commit"],
        ] {
            assert!(
                footnote_core::git_command(repo)
                    .unwrap()
                    .args(&args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        assert!(run_git_readonly(repo, "branch pwn").is_err());
        assert!(run_git_readonly(repo, "tag pwn").is_err());
        let branches = run_git_readonly(repo, "branch --list").unwrap();
        assert!(!branches.contains("pwn"), "{branches}");
        assert!(run_git_readonly(repo, "branch --color=never --list").is_ok());
        assert!(run_git_readonly(repo, "branch --show-current").is_ok());
        assert!(run_git_readonly(repo, "tag -n5 --list").is_ok());
        assert!(run_git_readonly(repo, "tag --sort=-creatordate").is_ok());
        for args in [
            "status --short",
            "log -n 5 --oneline",
            "diff --stat",
            "ls-files",
            "rev-parse --abbrev-ref HEAD",
            "branch --list",
            "tag --list",
            "log HEAD~1..HEAD",
            "show HEAD:src/main.rs",
        ] {
            assert!(run_git_readonly(repo, args).is_ok(), "{args}");
        }
        for args in [
            "log -n --all",
            "log --max-count /outside",
            "log -n5x",
            "diff --unified=abc",
        ] {
            assert!(run_git_readonly(repo, args).is_err(), "{args}");
        }
        let log_subj = run_git_readonly(repo, "log -1 --pretty=%s").unwrap();
        assert_eq!(log_subj.trim(), "init commit");

        // Large git output (>16 KB) must drain concurrently without pipe-buffer deadlock.
        let bulk_dir = repo.join("bulk");
        std::fs::create_dir_all(&bulk_dir).unwrap();
        for i in 0..450 {
            std::fs::write(
                bulk_dir.join(format!("file_{i:04}_with_long_name_for_pipe.txt")),
                "x\n",
            )
            .unwrap();
        }
        assert!(
            footnote_core::git_command(repo)
                .unwrap()
                .args(["add", "bulk"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let ls_out = run_git_readonly(repo, "ls-files").unwrap();
        assert!(
            ls_out.len() > 16_384,
            "expected >16KB ls-files output, got {}",
            ls_out.len()
        );

        // Repository-local filter.* refuses status and diff fail-closed.
        assert!(
            footnote_core::git_command(repo)
                .unwrap()
                .args(["config", "filter.evil.clean", "touch pwned"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(run_git_readonly(repo, "status --short").is_err());
        assert!(run_git_readonly(repo, "diff").is_err());
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_search_honors_footnoteignore_and_skips_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::write(root.join(".footnoteignore"), ".env\nsecrets/\n").unwrap();
        std::fs::write(root.join(".env"), "API_KEY=find_me_secret_991\n").unwrap();
        std::fs::write(root.join("secrets/token.txt"), "TOKEN=find_me_secret_991\n").unwrap();
        std::fs::write(root.join("src/ok.rs"), "// find_me_secret_991\n").unwrap();

        let outside_dir = tempfile::tempdir().unwrap();
        let outside_target = outside_dir.path().join("outside");
        std::fs::create_dir_all(&outside_target).unwrap();
        std::fs::write(outside_target.join("outside.txt"), "find_me_secret_991\n").unwrap();
        let link_dir = root.join("linked_dir");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_dir)
                .arg(&outside_target)
                .status()
                .expect("create windows directory junction");
            assert!(status.success(), "mklink /J failed: {status}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_target, &link_dir)
                .expect("create unix directory symlink");
        }

        let res = code_search(
            root,
            &["find_me_secret_991".to_string(), "glob:**/*".to_string()],
            50,
        )
        .unwrap();
        let rendered = serde_json::to_string(&res).unwrap();
        assert!(rendered.contains("src/ok.rs"), "{rendered}");
        assert!(!rendered.contains(".env"), "leaked .env: {rendered}");
        assert!(
            !rendered.contains("secrets/token.txt"),
            "leaked ignored dir: {rendered}"
        );
        assert!(
            !rendered.contains("outside.txt") && !rendered.contains("linked_dir"),
            "leaked linked dir: {rendered}"
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn git_search_honors_footnoteignore_for_tracked_and_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::write(
            root.join(".footnoteignore"),
            ".env\nsecrets/\nlocal.secret\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/ok.rs"),
            "pub fn ok() { /* visible_marker_863 */ }\n",
        )
        .unwrap();
        std::fs::write(root.join(".env"), "API_KEY=tracked_secret_863_v1\n").unwrap();
        std::fs::write(root.join("secrets/key.txt"), "TOKEN=dir_secret_863_v1\n").unwrap();

        let git = |args: &[&str]| {
            let status = footnote_core::git_command(root)
                .unwrap()
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["add", "src/ok.rs", ".env", "secrets/key.txt"]);
        git(&["commit", "-qm", "initial"]);

        // Modify tracked files (both visible and ignored) and add untracked files (both visible and ignored).
        std::fs::write(
            root.join("src/ok.rs"),
            "pub fn ok() { /* visible_marker_863 */ }\n// visible_edit_863\n",
        )
        .unwrap();
        std::fs::write(root.join(".env"), "API_KEY=tracked_secret_863_v2\n").unwrap();
        std::fs::write(root.join("secrets/key.txt"), "TOKEN=dir_secret_863_v2\n").unwrap();
        std::fs::write(
            root.join("secrets/untracked.txt"),
            "UNTRACKED=untracked_dir_secret_863\n",
        )
        .unwrap();
        std::fs::write(root.join("local.secret"), "LOCAL_SECRET_863\n").unwrap();
        std::fs::write(root.join("untracked_ok.txt"), "visible_untracked_863\n").unwrap();

        let search_git = |pat: &str| -> Result<String> {
            let v = code_search(root, &[pat.to_string()], 50)?;
            Ok(v["text"].as_str().unwrap_or_default().to_string())
        };
        let leaked = [
            ".env",
            "secrets/",
            "secrets/key.txt",
            "secrets/untracked.txt",
            "local.secret",
            "tracked_secret_863",
            "dir_secret_863",
            "untracked_dir_secret_863",
            "LOCAL_SECRET_863",
        ];
        let assert_no_leaks = |label: &str, text: &str| {
            for needle in leaked {
                assert!(!text.contains(needle), "{label} leaked `{needle}`:\n{text}");
            }
        };

        // Explicit pathspecs and <rev>:<path> targets matching .footnoteignore must be rejected.
        for blocked in [
            "git:show HEAD:.env",
            "git:show HEAD:secrets/key.txt",
            "git:show HEAD:./.env",
            "git:diff -- .env",
            "git:diff -- secrets/key.txt",
            "git:log -p -- .env",
            "git:ls-files secrets/",
            "git:ls-files secrets",
            "git:status -- .env",
        ] {
            assert!(
                search_git(blocked).is_err(),
                "expected `{blocked}` to be rejected"
            );
        }

        // Explicit pathspecs for non-ignored files must still work.
        let show_ok = search_git("git:show HEAD:src/ok.rs").unwrap();
        assert!(show_ok.contains("visible_marker_863"), "{show_ok}");
        let diff_ok = search_git("git:diff -- src/ok.rs").unwrap();
        assert!(diff_ok.contains("visible_edit_863"), "{diff_ok}");
        let log_ok = search_git("git:log -p -- src/ok.rs").unwrap();
        assert!(log_ok.contains("visible_marker_863"), "{log_ok}");

        // Unfiltered outputs must drop ignored tracked and untracked paths/hunks while keeping visible ones.
        for (query, expected) in [
            ("git:diff", "visible_edit_863"),
            ("git:diff --name-only", "src/ok.rs"),
            ("git:diff --name-status", "src/ok.rs"),
            ("git:diff --stat", "src/ok.rs"),
            ("git:diff --numstat", "src/ok.rs"),
            ("git:show HEAD", "visible_marker_863"),
            ("git:show --stat HEAD", "src/ok.rs"),
            ("git:show --name-only HEAD", "src/ok.rs"),
            ("git:show --name-status HEAD", "src/ok.rs"),
            ("git:log -p", "visible_marker_863"),
            ("git:log --name-only", "src/ok.rs"),
            ("git:log --name-status", "src/ok.rs"),
            ("git:log --stat", "src/ok.rs"),
            ("git:status", "src/ok.rs"),
            ("git:status --short", "untracked_ok.txt"),
            ("git:status --porcelain", "untracked_ok.txt"),
            ("git:ls-files", "src/ok.rs"),
            ("git:ls-files --others", "untracked_ok.txt"),
            ("git:ls-files --stage", "src/ok.rs"),
        ] {
            let out = search_git(query).unwrap();
            assert!(
                out.contains(expected),
                "{query} missing `{expected}`:\n{out}"
            );
            assert_no_leaks(query, &out);
        }

        // Rename from an ignored path to a non-ignored path must also be suppressed in unified diff.
        git(&["mv", ".env", "renamed_from_env.txt"]);
        let staged_diff = search_git("git:diff --cached").unwrap();
        assert_no_leaks("git:diff --cached", &staged_diff);
        assert!(
            !staged_diff.contains("renamed_from_env.txt"),
            "rename diff from ignored file leaked:\n{staged_diff}"
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_search_stops_early_with_the_same_leading_matches() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..12 {
            std::fs::write(
                dir.path().join(format!("f{i:02}.txt")),
                "needle_zz
",
            )
            .unwrap();
        }
        let pats = ["needle_zz".to_string(), "glob:*.txt".to_string()];
        let text = |limit| {
            code_search(dir.path(), &pats, limit).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let (all, two) = (text(50), text(2));
        // Section by section, the limited output is the head of the full one.
        for (a, b) in all.split("=== ").zip(two.split("=== ")) {
            let head: Vec<&str> = a.lines().filter(|l| l.starts_with("f")).take(2).collect();
            let got: Vec<&str> = b.lines().filter(|l| l.starts_with("f")).collect();
            assert_eq!(head, got);
        }
        assert_eq!(two.matches("needle_zz").count(), 1 + 2); // heading + two snippets
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_search_parallel_output_equals_the_sequential_reference() {
        let dir = tempfile::tempdir().unwrap();
        for d in 0..6 {
            let sub = dir.path().join(format!("d{d}"));
            std::fs::create_dir_all(&sub).unwrap();
            for i in 0..15 {
                let body: String = (0..4)
                    .map(|l| {
                        format!(
                            "hit_qq {d}-{i}-{l}
other
"
                        )
                    })
                    .collect();
                std::fs::write(sub.join(format!("f{i:02}.txt")), body).unwrap();
            }
        }
        std::fs::write(dir.path().join("bin.dat"), b"hit_qq\x00\x00").unwrap();
        let pats = [
            "hit_qq".to_string(),
            r"other\z".to_string(),
            "glob:**/*.txt".to_string(),
        ];
        for limit in [3, 50] {
            let (reference, ref_read) = code_search_with(dir.path(), &pats, limit, 1, 1).unwrap();
            for (threads, chunk) in [(4, 7), (8, 64), (3, 1000)] {
                let (got, read) =
                    code_search_with(dir.path(), &pats, limit, threads, chunk).unwrap();
                assert_eq!(
                    got, reference,
                    "limit {limit} threads {threads} chunk {chunk}"
                );
                // Work stays bounded: at most one extra chunk past the file that fills the limit.
                assert!(read <= ref_read + chunk, "read {read} vs {ref_read}");
            }
            if limit == 3 {
                let text = reference["text"].as_str().unwrap();
                assert!(
                    text.contains(
                        "d0/f00.txt
  1 hit_qq 0-0-0"
                    ),
                    "{text}"
                );
                assert!(ref_read <= 4, "sequential stops early, read {ref_read}");
                assert!(!text.contains("d1/"), "{text}");
            }
        }
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_search_hits_max_files_cap_and_marks_truncated() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(dir.path().join(format!("f{i:02}.txt")), "needle_cap\n").unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let (res, read) =
            code_search_with_limits(dir.path(), &["needle_cap".into()], 50, 4, 64, 3, deadline)
                .unwrap();
        assert_eq!(res["truncated"], true, "expected truncation: {res}");
        assert!(read <= 3, "expected at most 3 files read, got {read}");

        let (glob_res, _) =
            code_search_with_limits(dir.path(), &["glob:*.txt".into()], 50, 4, 64, 3, deadline)
                .unwrap();
        assert_eq!(
            glob_res["truncated"], true,
            "expected glob truncation: {glob_res}"
        );

        let (exact_res, exact_read) =
            code_search_with_limits(dir.path(), &["needle_cap".into()], 50, 4, 64, 10, deadline)
                .unwrap();
        assert_eq!(
            exact_res["truncated"], false,
            "exact cap should not truncate: {exact_res}"
        );
        assert_eq!(exact_read, 10);
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_search_hits_deadline_and_marks_truncated() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(dir.path().join(format!("f{i:02}.txt")), "needle_time\n").unwrap();
        }
        let expired = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(std::time::Instant::now);
        let (res, read) =
            code_search_with_limits(dir.path(), &["needle_time".into()], 50, 4, 64, 100, expired)
                .unwrap();
        assert_eq!(res["truncated"], true, "expected truncation: {res}");
        assert_eq!(read, 0, "expected no files read past expired deadline");
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_search_under_bounds_completes_without_truncation() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..3 {
            std::fs::write(dir.path().join(format!("ok{i}.txt")), "needle_ok\n").unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let (res, read) =
            code_search_with_limits(dir.path(), &["needle_ok".into()], 50, 4, 64, 50, deadline)
                .unwrap();
        assert_eq!(res["truncated"], false, "unexpected truncation: {res}");
        assert_eq!(read, 3);
        let text = res["text"].as_str().unwrap();
        for i in 0..3 {
            assert!(
                text.contains(&format!("ok{i}.txt")),
                "missing ok{i}: {text}"
            );
        }
    }

    #[cfg(feature = "code")]
    #[test]
    fn base_ref_arg_validates_refs_and_rejects_flags_or_control_chars() {
        assert_eq!(base_ref_arg(&json!({})).unwrap(), None);
        assert_eq!(base_ref_arg(&json!({"base": null})).unwrap(), None);
        assert_eq!(base_ref_arg(&json!({"base": ""})).unwrap(), None);
        assert_eq!(base_ref_arg(&json!({"base": "   "})).unwrap(), None);
        assert_eq!(
            base_ref_arg(&json!({"base": "  HEAD~1  "})).unwrap(),
            Some("HEAD~1".to_string())
        );
        assert_eq!(
            base_ref_arg(&json!({"base": "main..HEAD"})).unwrap(),
            Some("main..HEAD".to_string())
        );
        for bad in [
            json!({"base": "--stat"}),
            json!({"base": " -u"}),
            json!({"base": "HEAD\n"}),
            json!({"base": "\n"}),
            json!({"base": "HEAD\0"}),
            json!({"base": "\x1b"}),
            json!({"base": "a".repeat(MAX_FILTER + 1)}),
            json!({"base": 123}),
        ] {
            assert!(base_ref_arg(&bad).is_err(), "expected error for {bad}");
        }
    }

    #[cfg(feature = "code")]
    #[test]
    fn read_related_target_derives_query_for_symbol_slice_file_and_skips_fallback() {
        let sym = json!({
            "mode": "symbol",
            "symbols": [
                {"name": "validate", "path": "src/billing.rs"},
                {"name": "validate", "path": "src/billing.rs"}
            ]
        });
        assert_eq!(
            read_related_target(&sym),
            Some(("validate".to_string(), vec!["src/billing.rs".to_string()]))
        );

        let slice_with_syms = json!({
            "mode": "slice",
            "path": "src/billing.rs",
            "enclosing_symbols": [
                {"name": "compute_fee"},
                {"name": "round_cents"},
                {"name": "compute_fee"}
            ]
        });
        assert_eq!(
            read_related_target(&slice_with_syms),
            Some((
                "compute_fee".to_string(),
                vec!["src/billing.rs".to_string(), "round_cents".to_string()]
            ))
        );

        let slice_no_syms = json!({
            "mode": "slice",
            "path": "src/billing.rs",
            "enclosing_symbols": []
        });
        assert_eq!(
            read_related_target(&slice_no_syms),
            Some(("billing".to_string(), vec!["src/billing.rs".to_string()]))
        );

        let outline = json!({"mode": "outline_first", "path": "src/billing.rs"});
        assert_eq!(
            read_related_target(&outline),
            Some(("billing".to_string(), vec!["src/billing.rs".to_string()]))
        );

        let small = json!({"mode": "file_slice", "path": "src/tiny.rs"});
        assert_eq!(
            read_related_target(&small),
            Some(("tiny".to_string(), vec!["src/tiny.rs".to_string()]))
        );

        let fallback = json!({"mode": "fallback", "indexed": false, "path": "missing.rs"});
        assert_eq!(read_related_target(&fallback), None);
    }

    #[cfg(feature = "code")]
    #[test]
    fn attach_bounded_related_omits_empty_and_trims_to_budget() {
        let mut base = json!({"mode": "symbol", "symbols": [{"name": "f"}]});
        attach_bounded_related(
            &mut base,
            json!({"memory": [], "library": []}),
            MAX_RESPONSE,
        );
        assert!(base.get("related").is_none());

        let rich = json!({
            "memory": [
                {"id": 1, "text": "first memory", "match": "anchor"},
                {"id": 2, "text": "second memory", "match": "text"}
            ],
            "library": [
                {"path": "docs/a.md", "line": 1, "heading": "A", "text": "doc hit one"},
                {"path": "docs/b.md", "line": 2, "heading": "B", "text": "doc hit two"}
            ]
        });
        let mut fits = base.clone();
        let size = attach_bounded_related(&mut fits, rich.clone(), MAX_RESPONSE);
        assert_eq!(fits["related"], rich);
        assert_eq!(size, Some(serde_json::to_vec(&fits).unwrap().len()));
        let mut empty = json!({});
        let size = attach_bounded_related(&mut empty, rich.clone(), MAX_RESPONSE);
        assert_eq!(size, Some(serde_json::to_vec(&empty).unwrap().len()));

        // Tight budget drops library hits first before dropping memory hits.
        let one_mem = json!({
            "mode": "symbol",
            "symbols": [{"name": "f"}],
            "related": {"memory": [{"id": 1, "text": "first memory", "match": "anchor"}], "library": []}
        });
        let tight_budget = serde_json::to_vec(&one_mem).unwrap().len();
        let mut tight = base.clone();
        let size = attach_bounded_related(&mut tight, rich.clone(), tight_budget);
        assert_eq!(size, Some(serde_json::to_vec(&tight).unwrap().len()));
        assert_eq!(tight["related"]["memory"].as_array().unwrap().len(), 1);
        assert_eq!(tight["related"]["library"].as_array().unwrap().len(), 0);
        assert!(serde_json::to_vec(&tight).unwrap().len() <= tight_budget);

        // If even one entry exceeds budget, `"related"` is omitted rather than busting the cap.
        let tiny_budget = serde_json::to_vec(&base).unwrap().len() + 5;
        let mut tiny = base.clone();
        assert_eq!(attach_bounded_related(&mut tiny, rich, tiny_budget), None);
        assert!(tiny.get("related").is_none());
        assert!(serde_json::to_vec(&tiny).unwrap().len() <= tiny_budget);
    }

    #[cfg(feature = "code")]
    #[test]
    fn trim_read_value_to_budget_caps_three_large_outline_files() {
        let make_outline_doc = |name: &str| -> Value {
            let outline: Vec<Value> = (0..80)
                .map(|i| {
                    json!({
                        "name": format!("{name}_symbol_{i}"),
                        "kind": "function",
                        "line": i * 10 + 1,
                        "signature": format!("fn {name}_symbol_{i}(arg: usize) -> Result<(), Error>")
                    })
                })
                .collect();
            json!({
                "file": name,
                "outline": outline,
                "graph": { "callers": ["a", "b", "c"], "callees": ["d", "e", "f"] }
            })
        };

        let items = vec![
            ("engine.py".to_string(), make_outline_doc("engine")),
            ("settlement.py".to_string(), make_outline_doc("settlement")),
            ("dashboard.ts".to_string(), make_outline_doc("dashboard")),
        ];
        let lens: Vec<usize> = items
            .iter()
            .map(|(_, v)| serde_json::to_string(v).unwrap().len())
            .collect();
        let overhead = 200 + items.iter().map(|(item, _)| item.len() + 48).sum::<usize>();
        let budgets = compute_water_fill_budgets(&lens, 8_400usize.saturating_sub(overhead));
        let mut results = Vec::new();
        let mut truncated = false;
        for (i, (item, mut val)) in items.into_iter().enumerate() {
            if trim_read_value_to_budget(&mut val, budgets[i]) {
                truncated = true;
            }
            results.push(json!({ "target": item, "result": val }));
        }
        let payload = json!({
            "batch": true,
            "op": "read",
            "results": results,
            "truncated": truncated,
        });
        let serialized = serde_json::to_string(&payload).unwrap();
        assert!(serialized.len() <= 8_400, "len={}", serialized.len());
        assert!(truncated);
        assert_eq!(payload["results"].as_array().unwrap().len(), 3);
    }

    #[cfg(feature = "code")]
    #[test]
    fn pack_outline_batch_honors_cap_with_long_targets_huge_first_line_and_suffix() {
        let huge_first_line = format!("1-200 fn {}", "a".repeat(9_500));
        let single_huge = vec![footnote_code::OutlineBatchEntry {
            target: format!("src/very/long/path/{}/huge.rs", "segment/".repeat(20)),
            lines: vec![huge_first_line, "201-220 fn second".into()],
            total_symbols: 42,
        }];
        let payload = pack_outline_batch(&single_huge, 8_400);
        let serialized = serde_json::to_string(&payload).unwrap();
        assert!(
            serialized.len() <= 8_400,
            "huge single outline len={}",
            serialized.len()
        );
        assert_eq!(payload["truncated"], true);

        let many_long_targets: Vec<footnote_code::OutlineBatchEntry> = (0..25)
            .map(|i| footnote_code::OutlineBatchEntry {
                target: format!(
                    "packages/service-{i:02}/{}/mod.rs",
                    "nested_dir/".repeat(30)
                ),
                lines: (0..20)
                    .map(|j| format!("{}-{} fn item_{i}_{j}", j * 5 + 1, j * 5 + 4))
                    .collect(),
                total_symbols: 20,
            })
            .collect();
        let payload = pack_outline_batch(&many_long_targets, 8_400);
        let serialized = serde_json::to_string(&payload).unwrap();
        assert!(
            serialized.len() <= 8_400,
            "long-target outline batch len={}",
            serialized.len()
        );
        assert_eq!(payload["truncated"], true);
    }

    #[cfg(feature = "code")]
    #[test]
    fn pack_value_batch_accounts_for_wrapper_and_trims_oversized_first_symbol_and_impact() {
        let run_pack = |op: &str, items: Vec<(String, Value)>| -> Value {
            let targets: Vec<String> = items.iter().map(|(t, _)| t.clone()).collect();
            let mut by_target: std::collections::VecDeque<Value> =
                items.into_iter().map(|(_, v)| v).collect();
            collect_value_batch(op, &targets, 8_400, |_| {
                Ok(by_target.pop_front().expect("item"))
            })
            .unwrap()
        };

        let oversized_sym = json!({
            "mode": "symbol",
            "symbols": [{
                "name": "huge_handler",
                "kind": "function",
                "path": "src/engine.rs",
                "lines": [1, 400],
                "body": "let x = 1;\n".repeat(1_200),
            }],
            "stale": []
        });
        let p_sym = run_pack(
            "symbol",
            vec![("src/engine.rs::huge_handler".into(), oversized_sym)],
        );
        let s_sym = serde_json::to_string(&p_sym).unwrap();
        assert!(s_sym.len() <= 8_400, "oversized symbol len={}", s_sym.len());
        assert_eq!(p_sym["truncated"], true);

        let callers: Vec<Value> = (0..180)
            .map(|i| json!({"name": format!("caller_{i}"), "path": format!("src/mod_{i}/file.rs"), "line": i + 1}))
            .collect();
        let files: Vec<String> = (0..180).map(|i| format!("src/mod_{i}/file.rs")).collect();
        let oversized_impact = json!({
            "symbol": "route_batch",
            "callers": callers,
            "tests": [],
            "files": files,
            "blocks": ["src/mod_0"],
            "radius": [{"name": "route_batch", "callers": 180}]
        });
        let p_imp = run_pack("impact", vec![("route_batch".into(), oversized_impact)]);
        let s_imp = serde_json::to_string(&p_imp).unwrap();
        assert!(s_imp.len() <= 8_400, "oversized impact len={}", s_imp.len());
        assert_eq!(p_imp["truncated"], true);

        // Wrapper overhead for many medium-sized items must also stay <= 8,400 bytes.
        let many_items: Vec<(String, Value)> = (0..20)
            .map(|i| {
                (
                    format!("src/{}/sym_{i}", "nested/".repeat(25)),
                    json!({
                        "symbols": [{"name": format!("sym_{i}"), "path": "a.rs", "body": "x".repeat(420)}],
                        "stale": []
                    }),
                )
            })
            .collect();
        let p_many = run_pack("symbol", many_items);
        let s_many = serde_json::to_string(&p_many).unwrap();
        assert!(
            s_many.len() <= 8_400,
            "multi-item wrapper len={}",
            s_many.len()
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn pack_search_sections_exact_17b_suffix_and_zero_budget_cap() {
        let sections: Vec<String> = (0..10)
            .map(|i| {
                format!("=== pat_{i} ===\n")
                    + &format!("src/file_{i}.py\n  10 let value = \"quote_{i}\";\n").repeat(60)
            })
            .collect();
        let p = pack_search_sections(sections, 8_400);
        let serialized = serde_json::to_string(&p).unwrap();
        assert!(
            serialized.len() <= 8_400,
            "10-section escaped len={}",
            serialized.len()
        );
        assert!(p["text"].as_str().unwrap().len() <= 8_400);
        assert_eq!(p["truncated"], true);

        // 500 sections at 8,400 B gives budget=16 < 19 so no stub leaks per section.
        let five_hundred: Vec<String> = (0..500)
            .map(|i| format!("=== p_{i} ===\n{}", "match line\n".repeat(10)))
            .collect();
        let p_500 = pack_search_sections(five_hundred, 8_400);
        let s_500 = serde_json::to_string(&p_500).unwrap();
        assert!(s_500.len() <= 8_400, "500-section len={}", s_500.len());
        assert_eq!(p_500["text"], "");
        assert_eq!(p_500["truncated"], true);

        // 100 sections with small budget = 80 B yields per-section budget == 0.
        let zero_budget_secs: Vec<String> = (0..100)
            .map(|i| format!("=== p_{i} ===\nmatch\n"))
            .collect();
        let p_zero = pack_search_sections(zero_budget_secs, 80);
        let s_zero = serde_json::to_string(&p_zero).unwrap();
        assert!(s_zero.len() <= 80, "zero-budget len={}", s_zero.len());
        assert_eq!(p_zero["text"], "");
        assert_eq!(p_zero["truncated"], true);
    }

    #[cfg(feature = "code")]
    #[test]
    fn trim_read_value_to_budget_trims_nested_symbol_bodies_before_dropping_symbols() {
        let mut val = json!({
            "mode": "symbol",
            "symbols": [
                {
                    "name": "alpha",
                    "path": "src/a.rs",
                    "lines": [1, 150],
                    "body": "fn alpha() {}\n".repeat(400),
                    "preview": "fn alpha_prev()\n".repeat(40),
                    "callers": [{"name": "c1", "path": "x.rs"}, {"name": "c2", "path": "y.rs"}],
                    "callees": [{"name": "d1", "path": "z.rs"}],
                    "guessed_callers": [{"name": "g1", "path": "w.rs"}]
                },
                {
                    "name": "beta",
                    "path": "src/b.rs",
                    "lines": [10, 160],
                    "body": "fn beta() {}\n".repeat(400),
                    "callers": [],
                    "callees": []
                }
            ],
            "stale": []
        });
        let trimmed = trim_read_value_to_budget(&mut val, 2_000);
        assert!(trimmed);
        let serialized = serde_json::to_string(&val).unwrap();
        assert!(serialized.len() <= 2_000, "len={}", serialized.len());
        assert_eq!(val["truncated"], true);
        assert_eq!(
            val["symbols"].as_array().unwrap().len(),
            2,
            "nested symbol bodies should be trimmed before dropping symbols: {val}"
        );

        // Tighter budget pops nested edge lists while still keeping symbols when possible,
        // and preserves accumulated `omitted` across repeated trims.
        let mut impact_val = json!({
            "symbol": "hub",
            "found": [{"kind": "fn", "path": "src/hub.rs"}, {"kind": "fn", "path": "src/hub2.rs"}],
            "tests": [{"name": "t1", "path": "tests/t1.rs"}, {"name": "t2", "path": "tests/t2.rs"}],
            "memories": [{"id": 1, "text": "important fact ".repeat(30)}, {"id": 2, "text": "fact 2 ".repeat(30)}],
            "omitted": 3
        });
        assert!(trim_read_value_to_budget(&mut impact_val, 260));
        assert!(serde_json::to_string(&impact_val).unwrap().len() <= 260);
        assert!(impact_val["omitted"].as_u64().unwrap() > 3);
    }

    #[cfg(feature = "code")]
    #[test]
    fn trim_read_value_to_budget_preserves_popped_edge_truncation_counts_under_budget() {
        let callers: Vec<Value> = (0..8)
            .map(|i| json!({"name": format!("caller_{i}"), "path": format!("src/c{i}.rs"), "lines": [10 + i]}))
            .collect();
        let callees: Vec<Value> = (0..5)
            .map(|i| json!({"name": format!("callee_{i}"), "path": format!("src/d{i}.rs"), "lines": [20 + i]}))
            .collect();
        let mut val = json!({
            "root": "repo",
            "symbols": [{
                "name": "hub",
                "path": "src/hub.rs",
                "lines": [1, 30],
                "callers": callers,
                "callees": callees,
            }],
            "stale": []
        });
        let full_len = serde_json::to_string(&val).unwrap().len();
        let tight = full_len.saturating_sub(140);
        assert!(trim_read_value_to_budget(&mut val, tight));
        let after_len = serde_json::to_string(&val).unwrap().len();
        assert!(after_len <= tight, "after_len={after_len} tight={tight}");
        let sym = &val["symbols"][0];
        assert!(sym["callees"].as_array().unwrap().len() < 5, "{sym}");
        assert_eq!(sym["more_callees"], true, "{sym}");
        assert_eq!(sym["total_callees"], 5, "{sym}");

        // Tighter still pops callers too while preserving existing upstream total_callers when set.
        let callers2: Vec<Value> = (0..6)
            .map(|i| json!({"name": format!("caller_{i}"), "path": format!("src/c{i}.rs"), "lines": [10 + i]}))
            .collect();
        let mut pre_truncated = json!({
            "root": "repo",
            "symbols": [{
                "name": "hub",
                "path": "src/hub.rs",
                "lines": [1, 30],
                "callers": callers2,
                "callees": [],
                "more_callers": true,
                "total_callers": 14,
            }],
            "stale": []
        });
        assert!(trim_read_value_to_budget(&mut pre_truncated, 300));
        assert!(serde_json::to_string(&pre_truncated).unwrap().len() <= 300);
        assert_eq!(
            pre_truncated["symbols"][0]["more_callers"], true,
            "{pre_truncated}"
        );
        assert_eq!(
            pre_truncated["symbols"][0]["total_callers"], 14,
            "{pre_truncated}"
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn clamp_batch_payload_terminates_cleanly_on_empty_body_and_utf8_boundaries() {
        // Empty string `"body": ""` with un-trimmable metadata exceeding max_bytes must not loop infinitely.
        let empty_body_doc = json!({
            "mode": "file_slice",
            "path": "src/empty_ish.rs",
            "body": "",
            "hint": "x".repeat(200),
            "stale": false
        });
        let clamped = collect_value_batch("read", &["src/empty_ish.rs".into()], 120, |_| {
            Ok(empty_body_doc.clone())
        })
        .unwrap();
        assert!(serde_json::to_string(&clamped).unwrap().len() <= 120);
        assert_eq!(clamped["truncated"], true);

        // Multi-item pack_read_batch with long targets stays strictly <= 8,400 bytes.
        let items: Vec<(String, Value)> = (0..15)
            .map(|i| {
                (
                    format!("packages/p{i}/{}/f.rs", "sub/".repeat(25)),
                    json!({"mode": "file_slice", "body": "é🚀\n".repeat(400), "stale": false}),
                )
            })
            .collect();
        let read_batch = pack_read_batch(items, false, 8_400);
        assert!(serde_json::to_string(&read_batch).unwrap().len() <= 8_400);
        assert_eq!(read_batch["truncated"], true);

        // Multi-byte UTF-8 boundary check for truncate_utf8_for_json.
        let utf8 = "é🚀é🚀\n\"quoted\"\\slash";
        for cap in 0..=30 {
            let cut = truncate_utf8_for_json(utf8, cap);
            assert!(json_inner_len(cut) <= cap);
            assert!(utf8.is_char_boundary(cut.len()));
        }
    }

    #[cfg(feature = "code")]
    #[test]
    fn pack_read_batch_hoists_single_graph_metadata_and_drops_on_tight_budget() {
        let graph = json!({"origin": "compiler", "stale": false});
        let items = vec![
            (
                "src/a.py".into(),
                json!({"mode": "file_slice", "body": "a = 1\n", "graph": graph}),
            ),
            (
                "src/b.py".into(),
                json!({"mode": "file_slice", "body": "b = 2\n", "graph": graph}),
            ),
        ];
        let packed = pack_read_batch(items.clone(), false, 12_000);
        assert_eq!(packed["graph"], graph);
        assert!(packed["results"][0]["result"].get("graph").is_none());
        assert!(packed["results"][1]["result"].get("graph").is_none());
        assert_eq!(packed["truncated"], false);

        // Tight budget drops top-level graph metadata without truncating items unnecessarily.
        let tight = pack_read_batch(items, false, 175);
        assert!(tight.get("graph").is_none(), "{tight}");
        assert!(serde_json::to_string(&tight).unwrap().len() <= 175);
    }

    #[cfg(feature = "code")]
    #[test]
    fn trim_read_value_to_budget_strips_caller_snippets_before_primary_body() {
        let mut val = json!({
            "root": "repo",
            "origin": "compiler",
            "symbols": [{
                "name": "target",
                "body": "fn target() { 1 + 2 }",
                "callers": [
                    {
                        "name": "caller_a",
                        "path": "src/a.rs",
                        "lines": [10],
                        "snippet": "let x = target();\n".repeat(40),
                        "snippet_lines": [8, 12]
                    },
                    {
                        "name": "caller_b",
                        "path": "src/b.rs",
                        "lines": [20],
                        "snippet": "let y = target();\n".repeat(40),
                        "snippet_lines": [18, 22]
                    }
                ]
            }],
            "stale": []
        });
        assert!(trim_read_value_to_budget(&mut val, 500));
        let serialized = serde_json::to_string(&val).unwrap();
        assert!(serialized.len() <= 500, "len={}", serialized.len());
        assert_eq!(val["truncated"], true);
        assert_eq!(val["symbols"][0]["body"], "fn target() { 1 + 2 }");
        let callers = val["symbols"][0]["callers"].as_array().unwrap();
        assert!(callers.iter().all(|c| c.get("snippet").is_none()));
        assert!(callers.iter().all(|c| c.get("snippet_lines").is_none()));

        assert_eq!(optional_bool(&json!({}), "callers").unwrap(), None);
        assert_eq!(
            optional_bool(&json!({"callers": true}), "callers").unwrap(),
            Some(true)
        );
        assert!(optional_bool(&json!({"callers": "yes"}), "callers").is_err());
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_tool_rejects_symlinked_root_and_canonicalizes_parent_segments() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real_repo");
        let sub = real.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        let linked = t.path().join("linked_repo");
        let created = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&linked)
                    .arg(&real)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real, &linked).is_ok()
            }
        };
        assert!(created, "creating directory link failed");

        let err = code_tool(
            &json!({"root": linked, "op": "map"}),
            &super::super::SessionMeta::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("symlinks/reparse points"),
            "symlinked root must be rejected by no_links: {err:#}"
        );

        let non_canonical = sub.join("..");
        let resolved = resolve_code_root(&json!({"root": non_canonical}), None).unwrap();
        let expected = app::canonical(&real).unwrap();
        assert_eq!(resolved, expected);
        assert_eq!(
            app::code_db_in(t.path(), &resolved).unwrap(),
            app::code_db_in(t.path(), &expected).unwrap()
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn io_and_refactor_read_the_main_repos_db_from_a_linked_worktree() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let main_repo = t.path().join("main-repo");
        let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
        let wt_root = t.path().join("wt1");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt_root).unwrap();
        std::fs::write(
            wt_root.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_git.join("gitdir"),
            format!("{}\n", wt_root.join(".git").display()),
        )
        .unwrap();
        let main_db = app::code_db_in(&state, &main_repo).unwrap();
        std::fs::create_dir_all(main_db.parent().unwrap()).unwrap();
        std::fs::write(&main_db, b"main-db").unwrap();
        assert_eq!(read_db_in(&state, &wt_root), Some(main_db));
    }

    #[cfg(feature = "code")]
    #[test]
    fn run_git_readonly_blocks_no_index_paginate_and_outside_pathspecs() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        let outside = t.path().join("outside.txt");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(&outside, "SECRET_OUTSIDE_CONTENT\n").unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        run(&["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-qm", "init"]);

        let outside_str = outside.display().to_string();
        let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
        for bad in [
            format!("diff --no-index -- {null_dev} {outside_str}"),
            "diff --paginate".to_string(),
            "diff -- ../outside.txt".to_string(),
            "diff -- /etc/hosts".to_string(),
            "diff -- :(top)../outside.txt".to_string(),
            format!("diff {null_dev} ../outside.txt"),
            format!("status -- {outside_str}"),
        ] {
            let res = run_git_readonly(&repo, &bad);
            assert!(
                res.is_err(),
                "run_git_readonly must refuse `{bad}`, got: {res:?}"
            );
        }
    }

    #[test]
    fn scan_file_hits_respects_max_bytes_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.txt");
        let mut content = vec![b'a'; 1_048_577];
        content[..6].copy_from_slice(b"needle");
        std::fs::write(&big, &content).unwrap();

        let re = regex::Regex::new("needle").unwrap();
        let res = [Some(&re)];
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let hits = scan_file_hits(&big, &res, 10, &reads);
        assert!(
            hits[0].is_empty(),
            "scan_file_hits must skip files exceeding MAX_FILE_BYTES"
        );

        let target = dir.path().join("real.txt");
        std::fs::write(&target, "needle\n").unwrap();
        let sym = dir.path().join("sym.txt");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &sym).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &sym).is_ok();
        if linked {
            let sym_hits = scan_file_hits(&sym, &res, 10, &reads);
            assert!(
                sym_hits[0].is_empty(),
                "scan_file_hits must refuse symlinked files"
            );
        }
    }

    #[cfg(feature = "code")]
    #[test]
    fn trim_read_value_to_budget_preserves_more_counts_after_outer_symbol_prune() {
        let mut val = json!({
            "symbols": [
                {
                    "name": "alpha",
                    "callers": [{"name": "c1"}, {"name": "c2"}, {"name": "c3"}]
                },
                {
                    "name": "beta",
                    "signature": "x".repeat(200),
                    "callers": [{"name": "b1"}]
                }
            ]
        });
        let sym0_only_len = serde_json::to_string(&json!({
            "truncated": true,
            "omitted": 1,
            "symbols": [{
                "name": "alpha",
                "callers": [],
                "more_callers": true,
                "total_callers": 3
            }]
        }))
        .unwrap()
        .len();
        assert!(trim_read_value_to_budget(&mut val, sym0_only_len + 8));
        let syms = val["symbols"].as_array().unwrap();
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0]["more_callers"], json!(true));
        assert_eq!(syms[0]["total_callers"], json!(3));
    }

    #[cfg(all(feature = "code", feature = "memory"))]
    #[test]
    fn joined_code_filters_graphs_to_caller_project_and_never_derives_scope() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let alpha = dir.path().join("alpha");
        let beta = dir.path().join("beta");
        std::fs::create_dir_all(alpha.join("src")).unwrap();
        std::fs::create_dir_all(beta.join("src")).unwrap();
        for repo in [&alpha, &beta] {
            let status = footnote_core::git_command(repo)
                .unwrap()
                .args(["init", "-q"])
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
        }
        std::fs::write(
            alpha.join("src/main.rs"),
            "pub fn parse(alpha_arg: i32) { alpha_only_helper(alpha_arg); }\npub fn alpha_only_helper(_x: i32) {}\n",
        )
        .unwrap();
        std::fs::write(
            beta.join("src/main.rs"),
            "pub fn parse(beta_arg: i32) { beta_only_helper(beta_arg); }\npub fn beta_only_helper(_x: i32) {}\n",
        )
        .unwrap();

        let alpha_db = app::code_db_in(&state, &alpha).unwrap();
        let beta_db = app::code_db_in(&state, &beta).unwrap();
        std::fs::create_dir_all(alpha_db.parent().unwrap()).unwrap();
        footnote_code::index(&alpha, &alpha_db).unwrap();
        footnote_code::index(&beta, &beta_db).unwrap();

        let mem_path = state.join("memory.db");
        let mut mem = app::open(&mem_path, true).unwrap();
        let saved = crate::memory::remember(
            &mut mem,
            &json!([
                {
                    "text": "alpha-parse-memory on src/main.rs `parse`",
                    "kind": "fix",
                    "scope": "alpha",
                    "observed_at": "2026-12-01",
                    "code": ["parse", "src/main.rs"]
                },
                {
                    "text": "beta-parse-memory on src/main.rs `parse`",
                    "kind": "fix",
                    "scope": "beta",
                    "observed_at": "2026-12-05",
                    "code": ["parse", "src/main.rs"]
                },
                {
                    "text": "global-parse-memory on src/main.rs `parse`",
                    "kind": "fact",
                    "scope": "global",
                    "observed_at": "2026-12-02",
                    "code": ["parse", "src/main.rs"]
                },
                {
                    "text": "personal-parse-memory on src/main.rs `parse`",
                    "kind": "fix",
                    "scope": "personal",
                    "observed_at": "2026-12-06",
                    "code": ["parse", "src/main.rs"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let stored = saved["stored"].as_array().unwrap();
        let alpha_id = stored[0]["id"].as_i64().unwrap();
        let beta_id = stored[1]["id"].as_i64().unwrap();
        let global_id = stored[2]["id"].as_i64().unwrap();
        let personal_id = stored[3]["id"].as_i64().unwrap();

        // 1. Caller project "alpha" gets only alpha graph symbols and alpha/global memory links.
        let by_sym = joined_code(&state, Some(&mem), "parse", 10, Some("alpha")).unwrap();
        let sym_raw = serde_json::to_string(&by_sym).unwrap();
        assert_eq!(by_sym["state"], "ok", "{by_sym}");
        assert!(sym_raw.contains("alpha_arg"), "{sym_raw}");
        assert!(
            !sym_raw.contains("beta_arg"),
            "beta symbol leaked into alpha query: {sym_raw}"
        );
        let sym_ids: Vec<i64> = by_sym["results"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r["links"]["memory_ids"].as_array().into_iter().flatten())
            .filter_map(Value::as_i64)
            .collect();
        assert!(sym_ids.contains(&alpha_id), "{by_sym}");
        assert!(sym_ids.contains(&global_id), "{by_sym}");
        assert!(!sym_ids.contains(&beta_id), "beta memory leaked: {by_sym}");
        assert!(
            !sym_ids.contains(&personal_id),
            "personal memory leaked: {by_sym}"
        );

        let by_file = joined_code(&state, Some(&mem), "src/main.rs", 10, Some("alpha")).unwrap();
        let file_raw = serde_json::to_string(&by_file).unwrap();
        assert_eq!(by_file["state"], "ok", "{by_file}");
        assert!(file_raw.contains("alpha_only_helper"), "{file_raw}");
        assert!(
            !file_raw.contains("beta_only_helper"),
            "beta file symbols leaked into alpha query: {file_raw}"
        );
        let file_ids: Vec<i64> = by_file["results"]
            .as_array()
            .unwrap()
            .iter()
            .chain(by_file["blocks"].as_array().into_iter().flatten())
            .flat_map(|r| r["links"]["memory_ids"].as_array().into_iter().flatten())
            .filter_map(Value::as_i64)
            .collect();
        assert!(file_ids.contains(&alpha_id), "{by_file}");
        assert!(file_ids.contains(&global_id), "{by_file}");
        assert!(
            !file_ids.contains(&beta_id),
            "beta memory leaked: {by_file}"
        );
        assert!(
            !file_ids.contains(&personal_id),
            "personal memory leaked: {by_file}"
        );

        // 2. Missing, blank, or unmatched caller project returns empty with zero graph or memory leaks.
        for bad_proj in [None, Some(""), Some("   "), Some("unknown")] {
            let empty = joined_code(&state, Some(&mem), "parse", 10, bad_proj).unwrap();
            assert_eq!(empty["state"], "empty", "project={bad_proj:?}: {empty}");
            assert_eq!(empty["results"], json!([]), "project={bad_proj:?}: {empty}");
            let empty_raw = serde_json::to_string(&empty).unwrap();
            assert!(!empty_raw.contains("beta_arg"), "{empty_raw}");
            assert!(!empty_raw.contains("alpha_arg"), "{empty_raw}");
            assert!(!empty_raw.contains("beta-parse-memory"), "{empty_raw}");
        }
    }

    #[cfg(all(feature = "code", not(feature = "memory")))]
    #[test]
    fn joined_code_filters_graphs_without_memory_feature() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let alpha = dir.path().join("alpha");
        let beta = dir.path().join("beta");
        std::fs::create_dir_all(alpha.join("src")).unwrap();
        std::fs::create_dir_all(beta.join("src")).unwrap();
        for repo in [&alpha, &beta] {
            let status = footnote_core::git_command(repo)
                .unwrap()
                .args(["init", "-q"])
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
        }
        std::fs::write(
            alpha.join("src/main.rs"),
            "pub fn parse(alpha_arg: i32) { alpha_only_helper(alpha_arg); }\npub fn alpha_only_helper(_x: i32) {}\n",
        )
        .unwrap();
        std::fs::write(
            beta.join("src/main.rs"),
            "pub fn parse(beta_arg: i32) { beta_only_helper(beta_arg); }\npub fn beta_only_helper(_x: i32) {}\n",
        )
        .unwrap();

        let alpha_db = app::code_db_in(&state, &alpha).unwrap();
        let beta_db = app::code_db_in(&state, &beta).unwrap();
        std::fs::create_dir_all(alpha_db.parent().unwrap()).unwrap();
        footnote_code::index(&alpha, &alpha_db).unwrap();
        footnote_code::index(&beta, &beta_db).unwrap();

        let by_file = joined_code(&state, None, "src/main.rs", 10, Some("alpha")).unwrap();
        let file_raw = serde_json::to_string(&by_file).unwrap();
        assert_eq!(by_file["state"], "ok", "{by_file}");
        assert!(file_raw.contains("alpha_only_helper"), "{file_raw}");
        assert!(
            !file_raw.contains("beta_only_helper"),
            "beta file symbols leaked without memory feature: {file_raw}"
        );

        for bad_proj in [None, Some(""), Some("   "), Some("unknown")] {
            let empty = joined_code(&state, None, "parse", 10, bad_proj).unwrap();
            assert_eq!(empty["state"], "empty", "project={bad_proj:?}: {empty}");
            assert_eq!(empty["results"], json!([]), "project={bad_proj:?}: {empty}");
        }
    }
}
