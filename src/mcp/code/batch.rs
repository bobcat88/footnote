//! Array `target` batches of `footnote_code`, packed and trimmed to their byte budgets.

use footnote_code::read::serialized_len;

use super::super::args::optional_bool_opt;
use super::super::{json_len, pop_sized};
use super::log_lean_code;
use super::search::code_search;
use crate::app;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn parse_target_batch(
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

pub(super) fn compute_water_fill_budgets(lens: &[usize], budget: usize) -> Vec<usize> {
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

pub(super) fn expand_read_targets(batch: &[String]) -> (Vec<String>, bool) {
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

pub(super) fn code_batch(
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
    if op == "impact" {
        ensure!(
            super::base_ref_arg(args)?.is_none(),
            "`base` applies only to diff impact (omit `target` or set `target=\"diff\"`)"
        );
    }
    if op == "symbol" && args["body"] == true && args["targeted"] == true {
        bail!("use only one of `body` and `targeted`");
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
        let callers_opt = optional_bool_opt(args, "callers")?.unwrap_or(false);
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
    let callers_opt = optional_bool_opt(args, "callers")?.unwrap_or(false);
    if op == "impact" {
        let project = app::code_project(root);
        let guard = footnote_code::GuardCtx::new(root);
        let impact_depth = depth.unwrap_or(3);
        return crate::code_pool::global_pool().with_conn(&db, |c| {
            collect_value_batch(op, batch, BATCH_MAX_BYTES, |item| {
                let mut v = app::code_impact_in(
                    c,
                    &db,
                    Some(&guard),
                    item,
                    impact_depth,
                    limit,
                    project.as_deref(),
                )?;
                super::annotate_impact_truncation(&mut v);
                Ok(v)
            })
        });
    }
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
    // `symbol` is the op left: one reader for the whole batch.
    crate::code_pool::global_pool().with_conn(&db, |c| {
        collect_value_batch(op, batch, BATCH_MAX_BYTES, |item| {
            let (v, stats) = footnote_code::lookup_with_stats_in(c, &db, root, item, sym_opts)?;
            log_lean_code(&stats);
            Ok(v)
        })
    })
}

pub(super) fn json_str_len(s: &str) -> usize {
    json_len(s)
}

pub(super) fn json_inner_len(s: &str) -> usize {
    json_str_len(s).saturating_sub(2)
}

pub(super) fn truncate_utf8_for_json(s: &str, max_json_inner: usize) -> &str {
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

/// `s` cut to end in `...` within `max_json_inner` escaped bytes; empty when not even the dots fit.
fn ellipsize_for_json(s: &str, max_json_inner: usize) -> String {
    if max_json_inner >= 3 {
        format!("{}...", truncate_utf8_for_json(s, max_json_inner - 3))
    } else {
        String::new()
    }
}

pub(super) fn pack_outline_batch(
    entries: &[footnote_code::OutlineBatchEntry],
    max_bytes: usize,
) -> Value {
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
                                ellipsize_for_json(line, avail)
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

pub(super) fn pack_read_batch(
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

pub(super) fn try_push_batch_value(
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

pub(super) fn finalize_value_batch(
    op: &str,
    results: Vec<Value>,
    truncated: bool,
    max_bytes: usize,
) -> Value {
    let mut payload = json!({
        "batch": true,
        "op": op,
        "results": results,
        "truncated": truncated,
    });
    clamp_batch_payload(&mut payload, "result", max_bytes);
    payload
}

pub(super) fn clamp_batch_payload(payload: &mut Value, single_field: &str, max_bytes: usize) {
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
                let mut cut = ellipsize_for_json(&s, target_jlen);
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

pub(super) fn collect_value_batch(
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

pub(super) fn preserve_popped_edge_counts(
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

pub(super) fn trim_read_value_to_budget(val: &mut Value, budget: usize) -> bool {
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
            let replacement = ellipsize_for_json(&orig, target_jlen);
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
                    val["symbols"][sym_idx][field] = json!(ellipsize_for_json(&orig, target_jlen));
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
