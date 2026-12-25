//! Rendering half of `footnote pack`: turns the collected items into the byte-bounded Markdown packet and its JSON rows.

use super::{CodeSymbolSlice, FileSummary, MemoryItem, UNTRUSTED_NOTE, collapse_ws};
use serde_json::{Value, json};

pub(super) struct RenderedPacket {
    pub(super) packet: String,
    pub(super) truncated: bool,
    pub(super) included_decisions: Vec<Value>,
    pub(super) included_memories: Vec<Value>,
    pub(super) included_code: Vec<Value>,
    pub(super) included_files: Vec<Value>,
}

fn format_memory_line(item: &MemoryItem, max_text_bytes: usize) -> String {
    let badge = if item.tags.iter().any(|t| t == "locked") {
        "locked"
    } else if item.tags.iter().any(|t| t == "decision") {
        "decision"
    } else if item.tags.iter().any(|t| t == "gotcha") {
        "gotcha"
    } else if item.tags.iter().any(|t| t == "binding") {
        "binding"
    } else {
        item.kind.as_str()
    };
    let text = truncate_utf8_bytes(&item.text, max_text_bytes);
    let by = item
        .external
        .as_ref()
        .map_or_else(String::new, |o| format!(" · {o}"));
    format!("- [#{} {badge} {}{by}] {text}\n", item.id, item.scope)
}

fn memory_to_json(item: &MemoryItem) -> Value {
    let mut row = json!({
        "id": item.id,
        "kind": item.kind,
        "scope": item.scope,
        "observed_at": item.observed_at,
        "tags": item.tags,
        "match": item.reason,
        "text": truncate_utf8_bytes(&item.text, 240),
    });
    if let Some(origin) = &item.external {
        row["origin"] = json!(origin);
    }
    row
}

fn format_edge_group(list: &[String], total: usize, label: &str) -> Option<String> {
    if list.is_empty() {
        return None;
    }
    let shown: Vec<&str> = list.iter().take(3).map(String::as_str).collect();
    let mut part = format!(" | {label}: {}", shown.join(", "));
    if total > shown.len() {
        part.push_str(&format!(" (+{} more)", total - shown.len()));
    }
    Some(part)
}

fn format_code_line(sym: &CodeSymbolSlice, max_sig_bytes: usize) -> String {
    let mut line = format!(
        "- `{}` ({}) {}:{}-{}",
        sym.name, sym.kind, sym.path, sym.start_line, sym.end_line
    );
    if !sym.signature.is_empty() && max_sig_bytes >= 16 {
        let sig = truncate_utf8_bytes(&sym.signature, max_sig_bytes);
        line.push_str(&format!(" | {sig}"));
    }
    if let Some(part) = format_edge_group(&sym.callers, sym.total_callers, "callers") {
        line.push_str(&part);
    }
    if let Some(part) = format_edge_group(&sym.callees, sym.total_callees, "callees") {
        line.push_str(&part);
    }
    line.push('\n');
    line
}

fn code_to_json(sym: &CodeSymbolSlice) -> Value {
    let mut obj = json!({
        "name": sym.name,
        "kind": sym.kind,
        "path": sym.path,
        "lines": [sym.start_line, sym.end_line],
        "signature": truncate_utf8_bytes(&sym.signature, 160),
        "references": sym.references,
        "callers": sym.callers,
        "callees": sym.callees,
    });
    if sym.total_callers > sym.callers.len() {
        obj["more_callers"] = json!(true);
        obj["total_callers"] = json!(sym.total_callers);
    }
    if sym.total_callees > sym.callees.len() {
        obj["more_callees"] = json!(true);
        obj["total_callees"] = json!(sym.total_callees);
    }
    obj
}

fn format_file_line(f: &FileSummary) -> String {
    let mut details = Vec::new();
    if let Some(lines) = f.lines {
        details.push(format!("{lines}L"));
    } else if !f.exists {
        details.push("missing".to_string());
    }
    if f.symbol_count > 0 {
        if f.top_symbols.is_empty() {
            details.push(format!("{} syms", f.symbol_count));
        } else {
            let preview: Vec<&str> = f.top_symbols.iter().take(3).map(String::as_str).collect();
            details.push(format!("{} syms: {}", f.symbol_count, preview.join(", ")));
        }
    }
    if details.is_empty() {
        format!("- `{}` ({})\n", f.path, f.source)
    } else {
        format!("- `{}` ({})\n", f.path, details.join(", "))
    }
}

fn file_to_json(f: &FileSummary) -> Value {
    json!({
        "path": f.path,
        "source": f.source,
        "exists": f.exists,
        "lines": f.lines,
        "bytes": f.bytes,
        "symbol_count": f.symbol_count,
        "top_symbols": f.top_symbols,
    })
}

pub(super) fn render_packet(
    project: &str,
    task: &str,
    budget: usize,
    decisions: &[MemoryItem],
    memories: &[MemoryItem],
    code_symbols: &[CodeSymbolSlice],
    files: &[FileSummary],
) -> RenderedPacket {
    let task_clean = collapse_ws(task);
    let task_cap = budget.saturating_div(4).clamp(40, 220);
    let task_shown = truncate_utf8_bytes(&task_clean, task_cap);
    let mut truncated = task_shown != task_clean;

    let mut header =
        format!("# Context Packet: {project}\nTask: {task_shown}\n<!-- {UNTRUSTED_NOTE} -->\n");
    if header.len() > budget {
        header = format!("# Context Packet: {project}\nTask: {task_shown}\n");
        if header.len() > budget {
            header = truncate_utf8_bytes(&header, budget);
        }
        truncated = true;
    }

    let remaining = budget.saturating_sub(header.len());

    // Allocate proportional base budgets across non-empty sections so every populated
    // section gets fair representation before leftover bytes cascade by priority.
    const WEIGHTS: [usize; 4] = [38, 27, 20, 15]; // decisions, code, memories, files
    let present = [
        !decisions.is_empty(),
        !code_symbols.is_empty(),
        !memories.is_empty(),
        !files.is_empty(),
    ];
    let total_weight: usize = WEIGHTS
        .iter()
        .zip(present.iter())
        .filter_map(|(&w, &p)| p.then_some(w))
        .sum();

    let mut sec_text = [String::new(), String::new(), String::new(), String::new()];
    let mut sec_used = [0usize; 4];
    let mut sec_next = [0usize; 4];

    let mut inc_decisions: Vec<Value> = Vec::new();
    let mut inc_code: Vec<Value> = Vec::new();
    let mut inc_memories: Vec<Value> = Vec::new();
    let mut inc_files: Vec<Value> = Vec::new();

    let add_items = |idx: usize,
                     cap_add: usize,
                     sec_text: &mut [String; 4],
                     sec_used: &mut [usize; 4],
                     sec_next: &mut [usize; 4],
                     inc_decisions: &mut Vec<Value>,
                     inc_code: &mut Vec<Value>,
                     inc_memories: &mut Vec<Value>,
                     inc_files: &mut Vec<Value>,
                     truncated: &mut bool| {
        let mut avail = cap_add;
        let heading = match idx {
            0 => "\n## Decisions & Guardrails\n",
            1 => "\n## Code Graph\n",
            2 => "\n## Anchored Memories\n",
            _ => "\n## Target Files\n",
        };
        let ensure_heading = |buf: &mut String, avail: &mut usize, used: &mut usize| -> bool {
            if buf.is_empty() {
                if *avail <= heading.len() {
                    return false;
                }
                buf.push_str(heading);
                *avail -= heading.len();
                *used += heading.len();
            }
            true
        };

        match idx {
            0 | 2 => {
                let items = if idx == 0 { decisions } else { memories };
                let out_json = if idx == 0 {
                    inc_decisions
                } else {
                    inc_memories
                };
                while sec_next[idx] < items.len() {
                    let item = &items[sec_next[idx]];
                    let full = format_memory_line(item, 220);
                    let need_head = if sec_text[idx].is_empty() {
                        heading.len()
                    } else {
                        0
                    };
                    if full.len() + need_head <= avail {
                        if !ensure_heading(&mut sec_text[idx], &mut avail, &mut sec_used[idx]) {
                            break;
                        }
                        sec_text[idx].push_str(&full);
                        avail -= full.len();
                        sec_used[idx] += full.len();
                        out_json.push(memory_to_json(item));
                        sec_next[idx] += 1;
                    } else if avail > need_head + 48 {
                        let body_avail = avail.saturating_sub(need_head);
                        let prefix_len = format_memory_line(item, 0).len();
                        let text_budget = body_avail.saturating_sub(prefix_len);
                        if text_budget >= 20 {
                            let clipped = format_memory_line(item, text_budget);
                            if clipped.len() <= body_avail
                                && ensure_heading(
                                    &mut sec_text[idx],
                                    &mut avail,
                                    &mut sec_used[idx],
                                )
                            {
                                sec_text[idx].push_str(&clipped);
                                sec_used[idx] += clipped.len();
                                out_json.push(memory_to_json(item));
                                sec_next[idx] += 1;
                                *truncated = true;
                                break;
                            }
                        }
                        break;
                    } else {
                        break;
                    }
                }
            }
            1 => {
                while sec_next[1] < code_symbols.len() {
                    let sym = &code_symbols[sec_next[1]];
                    let full = format_code_line(sym, 96);
                    let need_head = if sec_text[1].is_empty() {
                        heading.len()
                    } else {
                        0
                    };
                    if full.len() + need_head <= avail {
                        if !ensure_heading(&mut sec_text[1], &mut avail, &mut sec_used[1]) {
                            break;
                        }
                        sec_text[1].push_str(&full);
                        avail -= full.len();
                        sec_used[1] += full.len();
                        inc_code.push(code_to_json(sym));
                        sec_next[1] += 1;
                    } else {
                        // Try a shorter line without signature if that fits.
                        let compact = format_code_line(sym, 0);
                        if compact.len() + need_head <= avail {
                            if !ensure_heading(&mut sec_text[1], &mut avail, &mut sec_used[1]) {
                                break;
                            }
                            sec_text[1].push_str(&compact);
                            avail -= compact.len();
                            sec_used[1] += compact.len();
                            inc_code.push(code_to_json(sym));
                            sec_next[1] += 1;
                            *truncated = true;
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => {
                while sec_next[3] < files.len() {
                    let f = &files[sec_next[3]];
                    let full = format_file_line(f);
                    let need_head = if sec_text[3].is_empty() {
                        heading.len()
                    } else {
                        0
                    };
                    if full.len() + need_head <= avail {
                        if !ensure_heading(&mut sec_text[3], &mut avail, &mut sec_used[3]) {
                            break;
                        }
                        sec_text[3].push_str(&full);
                        avail -= full.len();
                        sec_used[3] += full.len();
                        inc_files.push(file_to_json(f));
                        sec_next[3] += 1;
                    } else {
                        break;
                    }
                }
            }
        }
    };

    if total_weight > 0 && remaining > 0 {
        // Pass 1: proportional base allocation.
        for idx in 0..4 {
            if !present[idx] {
                continue;
            }
            let share = remaining.saturating_mul(WEIGHTS[idx]) / total_weight;
            add_items(
                idx,
                share,
                &mut sec_text,
                &mut sec_used,
                &mut sec_next,
                &mut inc_decisions,
                &mut inc_code,
                &mut inc_memories,
                &mut inc_files,
                &mut truncated,
            );
        }

        // Pass 2: cascade any unused bytes in priority order (decisions -> code -> memories -> files).
        let used_pass1: usize = sec_used.iter().sum();
        let mut leftover = remaining.saturating_sub(used_pass1);
        for idx in 0..4 {
            if leftover == 0 || !present[idx] {
                continue;
            }
            let before = sec_used[idx];
            add_items(
                idx,
                leftover,
                &mut sec_text,
                &mut sec_used,
                &mut sec_next,
                &mut inc_decisions,
                &mut inc_code,
                &mut inc_memories,
                &mut inc_files,
                &mut truncated,
            );
            leftover = leftover.saturating_sub(sec_used[idx].saturating_sub(before));
        }
    }

    if sec_next[0] < decisions.len()
        || sec_next[1] < code_symbols.len()
        || sec_next[2] < memories.len()
        || sec_next[3] < files.len()
    {
        truncated = true;
    }

    let mut packet = header;
    // Render in clean reading order: Decisions, Memories, Code Graph, Target Files.
    for idx in [0usize, 2, 1, 3] {
        packet.push_str(&sec_text[idx]);
    }
    clamp_final_utf8(&mut packet, budget);

    RenderedPacket {
        packet,
        truncated,
        included_decisions: inc_decisions,
        included_memories: inc_memories,
        included_code: inc_code,
        included_files: inc_files,
    }
}

pub(super) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= 3 {
        let cut = s.floor_char_boundary(max_bytes);
        return s[..cut].to_string();
    }
    let cut = s.floor_char_boundary(max_bytes - 3);
    format!("{}...", s[..cut].trim_end())
}

fn clamp_final_utf8(s: &mut String, max_bytes: usize) {
    if s.len() > max_bytes {
        let cut = s.floor_char_boundary(max_bytes);
        s.truncate(cut);
    }
}
