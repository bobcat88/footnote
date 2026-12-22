use super::*;

/// Compact a uniform JSON array (objects, strings, or finite numbers) or 1-level JSON envelope
/// (`{..., "<k>": [...]}` with 1..=4 candidate arrays) of >= 8 items (> 1 KB) with zero detected secrets
/// into a schema-preserving summary + distributions + head/tail/anomaly rows (#381, #404).
/// Returns `None` if criteria do not match (e.g. mixed arrays or unsafe sibling subtrees).
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub fn filter_json_array(raw: &str) -> Option<String> {
    if raw.len() <= JSON_ARRAY_MIN_BYTES {
        return None;
    }
    filter_json_array_with_secret_flag(raw, contains_secrets(raw))
}

pub(super) fn filter_json_array_with_secret_flag(raw: &str, has_secrets: bool) -> Option<String> {
    if raw.len() <= JSON_ARRAY_MIN_BYTES || has_secrets {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let Value::Array(items) = serde_json::from_str::<Value>(trimmed).ok()? else {
            return None;
        };
        let sec = compact_json_array_section(&items, JSON_ARRAY_MAX_ANOMALIES)?;
        let mut out = Vec::with_capacity(sec.lines.len() + 1);
        out.push(format!("json array: {}", sec.descriptor));
        out.extend(sec.lines);
        let rendered = out.join("\n");
        return (rendered.len() < raw.len()).then_some(rendered);
    }

    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        let env = extract_json_envelope(trimmed)?;
        let mut out = Vec::new();
        if env.sections.len() == 1 {
            let (ek, items) = env.sections.into_iter().next()?;
            let sec = compact_json_array_section(&items, JSON_ARRAY_MAX_ANOMALIES)?;
            out.push(format!("json envelope ({ek}): {}", sec.descriptor));
            if !env.meta.is_empty() {
                out.push(format!("envelope: {}", env.meta.join(" | ")));
            }
            out.extend(sec.lines);
        } else {
            let per_sec_anomalies = (JSON_ARRAY_MAX_ANOMALIES / env.sections.len()).max(4);
            let mut compacted: Vec<(String, CompactedArray)> =
                Vec::with_capacity(env.sections.len());
            let mut total_items = 0usize;
            for (sk, items) in &env.sections {
                // Fail closed if any sibling candidate array is malformed or heterogeneous.
                let sec = compact_json_array_section(items, per_sec_anomalies)?;
                total_items += sec.item_count;
                compacted.push((sk.clone(), sec));
            }
            let key_list: Vec<&str> = compacted.iter().map(|(k, _)| k.as_str()).collect();
            out.push(format!(
                "json envelope ({}): {total_items} items across {} arrays",
                key_list.join(", "),
                compacted.len()
            ));
            if !env.meta.is_empty() {
                out.push(format!("envelope: {}", env.meta.join(" | ")));
            }
            for (sk, sec) in compacted {
                out.push(format!("section {sk}: {}", sec.descriptor));
                out.extend(sec.lines);
            }
        }
        let rendered = out.join("\n");
        return (rendered.len() < raw.len()).then_some(rendered);
    }

    None
}

pub(super) struct JsonEnvelope {
    meta: Vec<String>,
    sections: Vec<(String, Vec<Value>)>,
}

pub(super) struct CompactedArray {
    item_count: usize,
    pub(super) descriptor: String,
    pub(super) lines: Vec<String>,
}

pub(super) struct NumericStats {
    min: f64,
    median: f64,
    mean: f64,
    max: f64,
    outliers: Vec<usize>,
}

#[derive(Default, Clone, Copy)]
pub(super) struct KeyStats {
    count: usize,
    numeric_count: usize,
}

#[derive(Clone, Copy)]
pub(super) enum TokenScope {
    Level,
    Message,
}

#[derive(Clone, Copy)]
pub(super) enum AnomalyKeyRole {
    ErrorValue,
    BoolExpectTrue,
    BoolExpectFalse,
    Status,
    ExitCode,
    LevelToken,
    MessageToken,
}

pub(super) struct JsonAnomaly<'a> {
    priority: u8,
    diag_keys: Vec<&'a str>,
}

/// Bounded byte-counting writer that aborts serialization once a sibling subtree exceeds `limit`
/// while retaining up to `preview_cap` bytes for inline display without intermediate allocations.
pub(super) struct BoundedCountWriter {
    limit: usize,
    count: usize,
    preview: Vec<u8>,
    preview_cap: usize,
}

impl BoundedCountWriter {
    #[must_use]
    pub(super) fn new(limit: usize, preview_cap: usize) -> Self {
        Self {
            limit,
            count: 0,
            preview: Vec::with_capacity(preview_cap.min(limit)),
            preview_cap,
        }
    }

    #[must_use]
    pub(super) const fn count(&self) -> usize {
        self.count
    }

    #[must_use]
    pub(super) fn into_preview(self) -> Vec<u8> {
        self.preview
    }
}

impl Write for BoundedCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.count.saturating_add(buf.len());
        if next > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "envelope sibling limit exceeded",
            ));
        }
        if self.preview.len() < self.preview_cap {
            let take = (self.preview_cap - self.preview.len()).min(buf.len());
            self.preview.extend_from_slice(&buf[..take]);
        }
        self.count = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[must_use]
pub(super) fn is_blob_key(k: &str) -> bool {
    [
        "body",
        "description",
        "content",
        "diff",
        "raw",
        "html",
        "patch",
        "stack",
        "stack_trace",
        "traceback",
    ]
    .iter()
    .any(|&b| k.eq_ignore_ascii_case(b))
}

#[must_use]
pub(super) fn is_non_empty_scalar(v: &Value) -> bool {
    match v {
        Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => !s.trim().is_empty(),
        Value::Null | Value::Array(_) | Value::Object(_) => false,
    }
}

pub(super) fn lower_ascii_tok<'a>(raw: &str, buf: &'a mut [u8]) -> Option<&'a str> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > buf.len() || !bytes.is_ascii() {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..bytes.len()]).ok()
}

pub(super) fn classify_anomaly_key(k: &str) -> Option<AnomalyKeyRole> {
    let mut buf = [0u8; 20];
    let kl = lower_ascii_tok(k, &mut buf)?;
    match kl {
        "error" | "err" | "errors" | "error_code" | "error_message" | "errmsg" | "stack"
        | "stack_trace" | "traceback" | "exception" | "failure" | "failure_reason" | "failures" => {
            Some(AnomalyKeyRole::ErrorValue)
        }
        "ok" | "success" | "succeeded" | "passed" | "healthy" | "valid" => {
            Some(AnomalyKeyRole::BoolExpectTrue)
        }
        "failed" | "is_error" | "has_error" | "crashed" | "timed_out" | "timeout" => {
            Some(AnomalyKeyRole::BoolExpectFalse)
        }
        "status" | "status_code" | "http_status" => Some(AnomalyKeyRole::Status),
        "exit_code" | "returncode" => Some(AnomalyKeyRole::ExitCode),
        "level" | "severity" | "lvl" | "state" | "conclusion" | "outcome" | "result" | "phase"
        | "health" | "verdict" => Some(AnomalyKeyRole::LevelToken),
        "message" | "msg" | "detail" | "details" | "reason" | "summary" | "description"
        | "output" | "text" | "log" | "note" => Some(AnomalyKeyRole::MessageToken),
        _ => None,
    }
}

pub(super) fn is_numeric_skip_key(k: &str) -> bool {
    let mut buf = [0u8; 20];
    let Some(kl) = lower_ascii_tok(k, &mut buf) else {
        return false;
    };
    matches!(
        kl,
        "id" | "seq"
            | "index"
            | "idx"
            | "line"
            | "lineno"
            | "number"
            | "row"
            | "offset"
            | "ts"
            | "timestamp"
            | "time"
            | "created_at"
            | "updated_at"
    )
}

pub(super) fn count_nested_tree_entries(objs: &[&serde_json::Map<String, Value>]) -> usize {
    const MAX_NODES: usize = 4096;
    const MAX_DEPTH: usize = 8;
    let mut stack: Vec<(&serde_json::Map<String, Value>, usize)> = Vec::new();
    for &obj in objs {
        if let Some(Value::Array(kids)) = obj.get("children") {
            for kid in kids {
                if let Some(kmap) = kid.as_object() {
                    stack.push((kmap, 1));
                }
            }
        }
    }
    let mut total = 0usize;
    while let Some((node, depth)) = stack.pop() {
        total += 1;
        if total >= MAX_NODES {
            break;
        }
        if depth < MAX_DEPTH
            && let Some(Value::Array(kids)) = node.get("children")
        {
            for kid in kids {
                if let Some(kmap) = kid.as_object() {
                    stack.push((kmap, depth + 1));
                }
            }
        }
    }
    total
}

#[must_use]
pub(super) fn format_tree_children(kids: &[Value]) -> String {
    if kids.is_empty() {
        return "[]".into();
    }
    let mut items = Vec::with_capacity(kids.len().min(4));
    for kid in kids.iter().take(4) {
        if let Some(obj) = kid.as_object() {
            let label = ["name", "path", "id", "title"]
                .into_iter()
                .find_map(|k| obj.get(k).and_then(Value::as_str))
                .unwrap_or("node");
            if let Some(Value::Array(grandkids)) = obj.get("children")
                && !grandkids.is_empty()
            {
                items.push(format!("{label}/ ({})", grandkids.len()));
            } else {
                items.push(label.to_string());
            }
        } else {
            let compact = compact_json_val_with_cap(kid, 24);
            if !compact.is_empty() {
                items.push(compact);
            }
        }
    }
    if items.is_empty() {
        format!("[{} items]", kids.len())
    } else if kids.len() > 4 {
        format!("[{}, +{}]", items.join(","), kids.len() - 4)
    } else {
        format!("[{}]", items.join(","))
    }
}

/// Emit head (`<= 3`), up to `max_anomalies` priority-selected middle rows (`[anomaly]`),
/// elision gap counts (`... N more items ...`), and tail (`<= 2`) uniformly for object, string,
/// and numeric JSON arrays.
pub(super) fn push_head_mid_tail<F>(
    lines: &mut Vec<String>,
    len: usize,
    max_anomalies: usize,
    priorities: &[u8],
    mut format_item: F,
) where
    F: FnMut(usize, bool) -> String,
{
    let head = 3usize.min(len);
    for i in 0..head {
        lines.push(format_item(i, priorities.get(i).copied().unwrap_or(0) > 0));
    }
    if len > 5 {
        let tail_start = len - 2;
        let mut mid_anomalies: Vec<(usize, u8)> = (head..tail_start)
            .filter_map(|i| {
                let p = priorities.get(i).copied().unwrap_or(0);
                (p > 0).then_some((i, p))
            })
            .collect();
        let total_mid_anomalies = mid_anomalies.len();
        if mid_anomalies.len() > max_anomalies {
            if max_anomalies > 0 {
                mid_anomalies.select_nth_unstable_by(max_anomalies - 1, |a, b| {
                    b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))
                });
            }
            mid_anomalies.truncate(max_anomalies);
        }
        let mut selected_mid: Vec<usize> = mid_anomalies.into_iter().map(|(i, _)| i).collect();
        selected_mid.sort_unstable();

        let mut cursor = head;
        for &mid_idx in &selected_mid {
            if mid_idx > cursor {
                lines.push(format!("  ... {} more items ...", mid_idx - cursor));
            }
            lines.push(format_item(mid_idx, true));
            cursor = mid_idx + 1;
        }
        if tail_start > cursor {
            lines.push(format!("  ... {} more items ...", tail_start - cursor));
        }
        for idx in tail_start..len {
            lines.push(format_item(
                idx,
                priorities.get(idx).copied().unwrap_or(0) > 0,
            ));
        }
        if total_mid_anomalies > selected_mid.len() {
            lines.push(format!(
                "note: {} of {total_mid_anomalies} middle anomalous items shown",
                selected_mid.len()
            ));
        }
    } else if len > head {
        for idx in head..len {
            lines.push(format_item(
                idx,
                priorities.get(idx).copied().unwrap_or(0) > 0,
            ));
        }
    }
}

pub(super) fn detect_numeric_outliers(points: &[(usize, f64)]) -> Option<NumericStats> {
    if points.len() < JSON_ARRAY_MIN_ITEMS {
        return None;
    }
    let mut sorted: Vec<f64> = Vec::with_capacity(points.len());
    sorted.extend(points.iter().map(|(_, v)| *v));
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let trim = (n / 10).max(1);
    let (core_mean, core_std) = mean_and_std(&sorted[trim..n - trim]);
    let (full_mean, full_std) = mean_and_std(&sorted);
    let min = sorted[0];
    let median = sorted[n / 2];
    let max = sorted[n - 1];

    let mut outliers: Vec<usize> = Vec::new();
    for &(idx, val) in points {
        let core_hit = if core_std > 1e-9 {
            (val - core_mean).abs() > 4.0 * core_std
        } else {
            (val - median).abs() >= median.abs() * 0.5 + 1.0
        };
        let full_hit = full_std > 1e-9 && (val - full_mean).abs() > 3.0 * full_std;
        if core_hit || full_hit {
            outliers.push(idx);
        }
    }
    // Only flag rare spikes (< 25% of rows) as anomalies so uniform/bimodal distributions stay calm.
    if outliers.len() * 4 >= n {
        outliers.clear();
    }
    Some(NumericStats {
        min,
        median,
        mean: full_mean,
        max,
        outliers,
    })
}

#[must_use]
pub(super) fn format_summary_float(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 && v.abs() < 1e12 {
        format!("{:.0}", v)
    } else {
        format!("{v:.2}")
    }
}

#[must_use]
pub(super) fn is_supported_homogeneous_array(arr: &[Value]) -> bool {
    if arr.len() < JSON_ARRAY_MIN_ITEMS {
        return false;
    }
    arr.iter()
        .all(|it| it.as_object().is_some_and(|o| !o.is_empty()))
        || arr.iter().all(Value::is_string)
        || arr.iter().all(|it| it.as_f64().is_some_and(f64::is_finite))
}

pub(super) fn compact_json_array_section(
    items: &[Value],
    max_anomalies: usize,
) -> Option<CompactedArray> {
    if items.len() < JSON_ARRAY_MIN_ITEMS {
        return None;
    }
    if items
        .iter()
        .all(|v| v.as_object().is_some_and(|o| !o.is_empty()))
    {
        return compact_object_array(items, max_anomalies);
    }
    if items.iter().all(Value::is_string) {
        return compact_string_array(items, max_anomalies);
    }
    if items.iter().all(|v| v.as_f64().is_some_and(f64::is_finite)) {
        return compact_number_array(items, max_anomalies);
    }
    None
}

pub(super) fn compact_string_array(
    items: &[Value],
    max_anomalies: usize,
) -> Option<CompactedArray> {
    let strs: Vec<&str> = items
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    let mut priorities = Vec::with_capacity(strs.len());
    for &s in &strs {
        priorities.push(if has_unnegated_token(s, TokenScope::Message) {
            2
        } else {
            0
        });
    }
    let mut lines = Vec::new();
    push_head_mid_tail(
        &mut lines,
        items.len(),
        max_anomalies,
        &priorities,
        |idx, is_anom| {
            let cap = if is_anom { 220 } else { 80 };
            let rendered = compact_json_val_with_cap(&items[idx], cap);
            if is_anom {
                format!("  [{idx}] {rendered} [anomaly]")
            } else {
                format!("  [{idx}] {rendered}")
            }
        },
    );
    Some(CompactedArray {
        item_count: items.len(),
        descriptor: format!("{} strings", items.len()),
        lines,
    })
}

pub(super) fn compact_number_array(
    items: &[Value],
    max_anomalies: usize,
) -> Option<CompactedArray> {
    let mut points: Vec<(usize, f64)> = Vec::with_capacity(items.len());
    for (idx, val) in items.iter().enumerate() {
        let num = val.as_f64().filter(|x| x.is_finite())?;
        points.push((idx, num));
    }
    let stats = detect_numeric_outliers(&points)?;
    let mut priorities = vec![0u8; items.len()];
    for &idx in &stats.outliers {
        if let Some(slot) = priorities.get_mut(idx) {
            *slot = 1;
        }
    }
    let mut lines = Vec::new();
    lines.push(format!(
        "summary: min={}, median={}, mean={}, max={}",
        format_summary_float(stats.min),
        format_summary_float(stats.median),
        format_summary_float(stats.mean),
        format_summary_float(stats.max)
    ));
    push_head_mid_tail(
        &mut lines,
        items.len(),
        max_anomalies,
        &priorities,
        |idx, is_anom| {
            let rendered = &items[idx];
            if is_anom {
                format!("  [{idx}] {rendered} [anomaly]")
            } else {
                format!("  [{idx}] {rendered}")
            }
        },
    );
    Some(CompactedArray {
        item_count: items.len(),
        descriptor: format!("{} numbers", items.len()),
        lines,
    })
}

pub(super) fn compact_object_array(
    items: &[Value],
    max_anomalies: usize,
) -> Option<CompactedArray> {
    if items.len() < JSON_ARRAY_MIN_ITEMS {
        return None;
    }
    let objs: Vec<&serde_json::Map<String, Value>> = items
        .iter()
        .map(Value::as_object)
        .collect::<Option<Vec<_>>>()?;
    if objs.iter().any(|o| o.is_empty()) {
        return None;
    }

    // Single pass: collect key occurrence counts and finite numeric counts for schema check & outlier prefilter.
    let mut key_stats: BTreeMap<&str, KeyStats> = BTreeMap::new();
    for obj in &objs {
        for (k, v) in *obj {
            let entry = key_stats.entry(k.as_str()).or_default();
            entry.count += 1;
            if v.as_f64().is_some_and(f64::is_finite) {
                entry.numeric_count += 1;
            }
        }
    }
    let min_common = objs.len().div_ceil(2);
    let core_keys: std::collections::HashSet<&str> = key_stats
        .iter()
        .filter(|(_, s)| s.count >= min_common)
        .map(|(k, _)| *k)
        .collect();
    if core_keys.is_empty() {
        return None;
    }
    for obj in &objs {
        let shared = obj
            .keys()
            .filter(|k| core_keys.contains(k.as_str()))
            .count();
        if shared * 5 < obj.len() * 3 {
            return None;
        }
    }

    const PRIORITY_KEYS: &[&str] = &[
        "number",
        "id",
        "key",
        "name",
        "title",
        "full_name",
        "level",
        "severity",
        "state",
        "status",
        "kind",
        "type",
        "error",
        "error_code",
        "message",
        "msg",
        "service",
        "server",
        "host",
        "hostname",
        "node",
        "pod",
        "url",
        "path",
    ];
    let mut ordered_keys: Vec<&str> = Vec::with_capacity(key_stats.len());
    for &pk in PRIORITY_KEYS {
        if key_stats.contains_key(pk) {
            ordered_keys.push(pk);
        }
    }
    for &k in key_stats.keys() {
        if !ordered_keys.contains(&k) {
            ordered_keys.push(k);
        }
    }

    let listed_keys = if ordered_keys.len() > 12 {
        format!(
            "{}, +{} more",
            ordered_keys[..12].join(", "),
            ordered_keys.len() - 12
        )
    } else {
        ordered_keys.join(", ")
    };

    let mut lines = Vec::new();

    // Summarize low-cardinality categorical fields (e.g. `level: ERROR=2, INFO=98 | state: OPEN=12`).
    let mut dists = Vec::new();
    for &field in &[
        "level",
        "severity",
        "state",
        "status",
        "kind",
        "type",
        "conclusion",
    ] {
        if !key_stats.contains_key(field) {
            continue;
        }
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for obj in &objs {
            if let Some(s) = obj.get(field).and_then(Value::as_str) {
                *counts.entry(s).or_default() += 1;
            }
        }
        if !counts.is_empty() && counts.len() <= 6 {
            let parts: Vec<String> = counts
                .into_iter()
                .map(|(k, c)| format!("{k}={c}"))
                .collect();
            dists.push(format!("{field}: {}", parts.join(", ")));
        }
    }
    if !dists.is_empty() {
        lines.push(format!("summary: {}", dists.join(" | ")));
    }

    let nested_tree_entries = if key_stats.contains_key("children") {
        count_nested_tree_entries(&objs)
    } else {
        0
    };
    if nested_tree_entries > 0 {
        lines.push(format!(
            "tree: {nested_tree_entries} nested entries (depth-2 preview; full tree in handle)"
        ));
    }

    let anomalies = detect_json_anomalies(&objs, &key_stats);
    let priorities: Vec<u8> = anomalies
        .iter()
        .map(|a| a.as_ref().map_or(0, |x| x.priority))
        .collect();

    // Pick up to 4 most informative core non-blob keys first, filling from sparse non-blob keys if needed.
    let mut display_keys: Vec<&str> = ordered_keys
        .iter()
        .copied()
        .filter(|k| core_keys.contains(k) && !is_blob_key(k))
        .take(4)
        .collect();
    if display_keys.len() < 4 {
        for &k in &ordered_keys {
            if display_keys.len() >= 4 {
                break;
            }
            if !display_keys.contains(&k) && !is_blob_key(k) {
                display_keys.push(k);
            }
        }
    }
    if display_keys.is_empty() {
        display_keys.extend(ordered_keys.iter().copied().take(3));
    }

    push_head_mid_tail(
        &mut lines,
        objs.len(),
        max_anomalies,
        &priorities,
        |idx, _is_anom| {
            let obj = objs[idx];
            let anomaly = anomalies[idx].as_ref();
            let mut row_keys: Vec<&str> = Vec::with_capacity(display_keys.len() + 6);
            row_keys.extend_from_slice(&display_keys);
            if nested_tree_entries > 0
                && obj
                    .get("children")
                    .and_then(Value::as_array)
                    .is_some_and(|kids| !kids.is_empty())
                && !row_keys.contains(&"children")
            {
                row_keys.push("children");
            }
            if let Some(a) = anomaly {
                let diag_cap = row_keys.len() + 4;
                for &dk in &a.diag_keys {
                    if !row_keys.contains(&dk) && row_keys.len() < diag_cap {
                        row_keys.push(dk);
                    }
                }
                let anomaly_cap = display_keys.len() + 6;
                for &k in &ordered_keys {
                    if row_keys.len() >= anomaly_cap {
                        break;
                    }
                    if !row_keys.contains(&k)
                        && !is_blob_key(k)
                        && let Some(val) = obj.get(k)
                        && is_non_empty_scalar(val)
                    {
                        row_keys.push(k);
                    }
                }
            }
            let str_cap = if anomaly.is_some() { 220 } else { 64 };
            let mut parts = Vec::with_capacity(row_keys.len());
            for &k in &row_keys {
                if let Some(v) = obj.get(k) {
                    let rendered = if k == "children"
                        && let Some(kids) = v.as_array()
                        && !kids.is_empty()
                    {
                        format_tree_children(kids)
                    } else {
                        compact_json_val_with_cap(v, str_cap)
                    };
                    if !rendered.is_empty() {
                        parts.push(format!("{k}={rendered}"));
                    }
                }
            }
            if anomaly.is_some() {
                format!("  [{idx}] {} [anomaly]", parts.join(" "))
            } else {
                format!("  [{idx}] {}", parts.join(" "))
            }
        },
    );

    Some(CompactedArray {
        item_count: objs.len(),
        descriptor: format!(
            "{} items, {} keys ({listed_keys})",
            objs.len(),
            ordered_keys.len()
        ),
        lines,
    })
}

/// Extract 1..=4 homogeneous arrays (objects, strings, or finite numbers) from a 1-level JSON
/// envelope (`{..., "<k>": [...]}`). Refuses > 4 candidate arrays and any non-candidate sibling
/// exceeding `JSON_ENVELOPE_MAX_SIBLING_BYTES`.
pub(super) fn extract_json_envelope(trimmed: &str) -> Option<JsonEnvelope> {
    let Value::Object(mut root) = serde_json::from_str::<Value>(trimmed).ok()? else {
        return None;
    };
    let mut candidate_keys: Vec<String> = Vec::new();
    for (k, v) in &root {
        if let Value::Array(arr) = v
            && is_supported_homogeneous_array(arr)
        {
            candidate_keys.push(k.clone());
            if candidate_keys.len() > JSON_ENVELOPE_MAX_ARRAYS {
                return None;
            }
        }
    }
    if candidate_keys.is_empty() {
        return None;
    }

    let mut total_sibling_bytes = 0usize;
    let mut meta = Vec::new();
    for (k, v) in &root {
        if candidate_keys.contains(k) {
            continue;
        }
        let mut writer = BoundedCountWriter::new(JSON_ENVELOPE_MAX_SIBLING_BYTES, 160);
        if serde_json::to_writer(&mut writer, v).is_err() {
            return None;
        }
        let sibling_len = writer.count();
        total_sibling_bytes += sibling_len;
        if total_sibling_bytes > JSON_ENVELOPE_MAX_SIBLING_BYTES * 4 {
            return None;
        }
        let rendered = match v {
            Value::Null => "null".to_string(),
            Value::Array(_) | Value::Object(_) if sibling_len <= 160 => {
                String::from_utf8(writer.into_preview()).ok()?
            }
            _ => compact_json_val_with_cap(v, 96),
        };
        if !rendered.is_empty() {
            meta.push(format!("{k}={rendered}"));
        }
    }

    let mut sections = Vec::with_capacity(candidate_keys.len());
    for key in candidate_keys {
        let Some(Value::Array(items)) = root.remove(&key) else {
            return None;
        };
        sections.push((key, items));
    }
    Some(JsonEnvelope { meta, sections })
}

/// Scan object rows for explicit error/failure markers and statistical numeric outliers so anomalous
/// middle rows survive array elision.
pub(super) fn detect_json_anomalies<'a>(
    objs: &[&'a serde_json::Map<String, Value>],
    key_stats: &BTreeMap<&'a str, KeyStats>,
) -> Vec<Option<JsonAnomaly<'a>>> {
    let mut flags: Vec<Option<JsonAnomaly<'a>>> = (0..objs.len()).map(|_| None).collect();

    // Classify unique keys once before scanning rows to avoid O(N * K) lowercasing allocations.
    let role_keys: Vec<(&'a str, AnomalyKeyRole)> = key_stats
        .keys()
        .filter_map(|&k| classify_anomaly_key(k).map(|role| (k, role)))
        .collect();

    if !role_keys.is_empty() {
        for (idx, &obj) in objs.iter().enumerate() {
            for &(k, role) in &role_keys {
                let Some(v) = obj.get(k) else {
                    continue;
                };
                let hit = match role {
                    AnomalyKeyRole::ErrorValue => value_is_active_error(v),
                    AnomalyKeyRole::BoolExpectTrue => matches!(v, Value::Bool(false)),
                    AnomalyKeyRole::BoolExpectFalse => matches!(v, Value::Bool(true)),
                    AnomalyKeyRole::Status => {
                        v.as_i64().is_some_and(|c| (500..=599).contains(&c))
                            || v.as_str()
                                .is_some_and(|s| has_unnegated_token(s, TokenScope::Level))
                    }
                    AnomalyKeyRole::ExitCode => v.as_i64().is_some_and(|c| c != 0),
                    AnomalyKeyRole::LevelToken => v
                        .as_str()
                        .is_some_and(|s| has_unnegated_token(s, TokenScope::Level)),
                    AnomalyKeyRole::MessageToken => v
                        .as_str()
                        .is_some_and(|s| has_unnegated_token(s, TokenScope::Message)),
                };
                if hit {
                    record_anomaly(&mut flags[idx], 2, k);
                }
            }
        }
    }

    for (&k, &stats) in key_stats {
        if stats.numeric_count < JSON_ARRAY_MIN_ITEMS || is_numeric_skip_key(k) {
            continue;
        }
        let mut points: Vec<(usize, f64)> = Vec::with_capacity(stats.numeric_count);
        for (idx, obj) in objs.iter().enumerate() {
            if let Some(num) = obj.get(k).and_then(Value::as_f64)
                && num.is_finite()
            {
                points.push((idx, num));
            }
        }
        if let Some(num_stats) = detect_numeric_outliers(&points) {
            for idx in num_stats.outliers {
                record_anomaly(&mut flags[idx], 1, k);
            }
        }
    }

    flags
}

pub(super) fn record_anomaly<'a>(slot: &mut Option<JsonAnomaly<'a>>, priority: u8, key: &'a str) {
    match slot {
        Some(existing) => {
            existing.priority = existing.priority.max(priority);
            if !existing.diag_keys.contains(&key) {
                existing.diag_keys.push(key);
            }
        }
        None => {
            *slot = Some(JsonAnomaly {
                priority,
                diag_keys: vec![key],
            });
        }
    }
}

#[must_use]
pub(super) fn value_is_active_error(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => {
            let st = s.trim();
            !st.is_empty()
                && !["none", "null", "ok", "false", "0", "na", "n/a", "-"]
                    .iter()
                    .any(|&ign| st.eq_ignore_ascii_case(ign))
        }
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

#[must_use]
pub(super) fn has_unnegated_token(raw: &str, scope: TokenScope) -> bool {
    let mut prev: Option<&str> = None;
    let mut iter = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .peekable();
    let mut buf = [0u8; 32];
    while let Some(tok) = iter.next() {
        let is_hit = lower_ascii_tok(tok, &mut buf).is_some_and(|tl| match scope {
            TokenScope::Message => matches!(
                tl,
                "error"
                    | "fatal"
                    | "critical"
                    | "panic"
                    | "exception"
                    | "timeout"
                    | "oom"
                    | "traceback"
                    | "failed"
                    | "failure"
            ),
            TokenScope::Level => matches!(
                tl,
                "error"
                    | "err"
                    | "fatal"
                    | "critical"
                    | "crit"
                    | "alert"
                    | "emerg"
                    | "fail"
                    | "failed"
                    | "failure"
                    | "exception"
                    | "timeout"
                    | "panic"
                    | "crash"
                    | "crashed"
                    | "crashloopbackoff"
                    | "oomkilled"
                    | "imagepullbackoff"
                    | "errimagepull"
                    | "createcontainerconfigerror"
                    | "evicted"
                    | "terminated"
                    | "killed"
                    | "oom"
                    | "unhealthy"
                    | "degraded"
                    | "rejected"
                    | "denied"
                    | "aborted"
                    | "500"
                    | "502"
                    | "503"
                    | "504"
            ),
        });
        if is_hit {
            let next = iter.peek().copied();
            let negated = prev.is_some_and(|p| {
                ["0", "no", "zero", "without", "non"]
                    .iter()
                    .any(|&w| p.eq_ignore_ascii_case(w))
            }) || next.is_some_and(|n| {
                ["0", "none", "false"]
                    .iter()
                    .any(|&w| n.eq_ignore_ascii_case(w))
            });
            if !negated {
                return true;
            }
        }
        prev = Some(tok);
    }
    false
}

pub(super) fn mean_and_std(vals: &[f64]) -> (f64, f64) {
    if vals.is_empty() {
        return (0.0, 0.0);
    }
    let count = vals.len() as f64;
    let mean = vals.iter().sum::<f64>() / count;
    let var = vals
        .iter()
        .map(|v| {
            let d = *v - mean;
            d * d
        })
        .sum::<f64>()
        / count;
    (mean, var.sqrt())
}

#[must_use]
pub(super) fn compact_json_val_with_cap(v: &Value, max_str_chars: usize) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let mut out = String::with_capacity(max_str_chars.min(s.len()) + 5);
            out.push('"');
            let mut char_count = 0usize;
            let mut truncated = false;
            let take = max_str_chars.saturating_sub(3);
            let mut prefix_end_byte = 1usize;
            let mut first_word = true;
            'words: for word in s.split_whitespace() {
                if !first_word {
                    if char_count == take {
                        prefix_end_byte = out.len();
                    }
                    char_count += 1;
                    if char_count > max_str_chars {
                        truncated = true;
                        break;
                    }
                    out.push(' ');
                }
                first_word = false;
                for ch in word.chars() {
                    if char_count == take {
                        prefix_end_byte = out.len();
                    }
                    char_count += 1;
                    if char_count > max_str_chars {
                        truncated = true;
                        break 'words;
                    }
                    out.push(ch);
                }
            }
            if truncated {
                out.truncate(prefix_end_byte);
                out.push_str("...");
            }
            out.push('"');
            out
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                "[]".into()
            } else {
                let names: Vec<&str> = arr
                    .iter()
                    .take(3)
                    .filter_map(|it| {
                        it.as_str()
                            .or_else(|| it.get("name").and_then(Value::as_str))
                            .or_else(|| it.get("login").and_then(Value::as_str))
                    })
                    .collect();
                if names.is_empty() {
                    format!("[{} items]", arr.len())
                } else if arr.len() > 3 {
                    format!("[{}, +{}]", names.join(","), arr.len() - 3)
                } else {
                    format!("[{}]", names.join(","))
                }
            }
        }
        Value::Object(map) => {
            for k in ["login", "full_name", "name", "id", "title"] {
                if let Some(s) = map.get(k).and_then(Value::as_str) {
                    return s.to_string();
                }
            }
            format!("{{{} keys}}", map.len())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_array_preserves_middle_anomalies_numeric_outliers_and_skips_tiny() {
        let items: Vec<Value> = (0..60)
            .map(|i| {
                if i == 25 {
                    json!({
                        "id": i + 1,
                        "service": "auth-api",
                        "level": "ERROR",
                        "latency_ms": 14.0,
                        "error_code": "ERR-DB-TIMEOUT",
                        "message": "upstream pool exhausted while verifying session ERR-DB-TIMEOUT"
                    })
                } else if i == 45 {
                    json!({
                        "id": i + 1,
                        "service": "billing-api",
                        "level": "INFO",
                        "latency_ms": 999.99,
                        "error_code": "",
                        "message": "processed invoice cleanly with elevated upstream wait"
                    })
                } else {
                    json!({
                        "id": i + 1,
                        "service": "web-edge",
                        "level": "INFO",
                        "latency_ms": 11.5 + (i % 4) as f64 * 0.25,
                        "error_code": "",
                        "message": "request completed cleanly"
                    })
                }
            })
            .collect();
        let raw = serde_json::to_string(&items).unwrap();
        let text = filter_json_array(&raw).expect("compacts 60-item array");
        assert!(
            text.len() * 2 < raw.len(),
            "expected >50% reduction: {text}"
        );
        assert!(text.contains("json array: 60 items"), "{text}");
        assert!(text.contains("level: ERROR=1, INFO=59"), "{text}");
        assert!(
            text.contains("[25]") && text.contains("ERR-DB-TIMEOUT"),
            "{text}"
        );
        assert!(text.contains("[45]") && text.contains("999.99"), "{text}");

        // Arrays below JSON_ARRAY_MIN_BYTES (< 1024 B) return None.
        let tiny: Vec<Value> = (0..8).map(|i| json!({"id": i, "ok": true})).collect();
        let tiny_raw = serde_json::to_string(&tiny).unwrap();
        assert!(tiny_raw.len() < 1024);
        assert!(filter_json_array(&tiny_raw).is_none());
    }

    #[test]
    fn json_envelope_unwraps_single_array_guards_large_siblings_and_secrets() {
        let items: Vec<Value> = (0..40)
            .map(|i| {
                json!({
                    "id": i + 1,
                    "severity": if i == 20 { "FATAL" } else { "INFO" },
                    "error": if i == 20 { "E-FAIL-9" } else { "" },
                    "message": "background worker tick completed cleanly"
                })
            })
            .collect();
        let envelope = json!({
            "apiVersion": "v1",
            "kind": "List",
            "total_count": 40,
            "incomplete_results": false,
            "columns": ["id", "severity", "message"],
            "items": items
        });
        let raw = serde_json::to_string(&envelope).unwrap();
        let text = filter_json_array(&raw).expect("compacts envelope");
        assert!(
            text.len() * 2 < raw.len(),
            "expected >50% reduction: {text}"
        );
        assert!(text.contains("json envelope (items): 40 items"), "{text}");
        assert!(text.contains("total_count=40"), "{text}");
        assert!(text.contains("incomplete_results=false"), "{text}");
        assert!(text.contains("[20]") && text.contains("E-FAIL-9"), "{text}");

        // Refuse wrappers containing large sibling structures (> 512 bytes).
        let multi_heavy = json!({"large_context": "x".repeat(600), "items": items});
        assert!(filter_json_array(&serde_json::to_string(&multi_heavy).unwrap()).is_none());

        // Fail-closed secret guard.
        let secret_raw = raw.replace(
            "background worker tick completed cleanly",
            "token=ghp_1234567890abcdef1234567890abcdef",
        );
        assert!(filter_json_array(&secret_raw).is_none());
    }

    #[test]
    fn json_array_anomaly_keeps_non_blob_scalar_keys_and_excludes_blobs() {
        let items: Vec<Value> = (0..24)
            .map(|i| {
                if i == 11 {
                    json!({
                        "status": "critical",
                        "cpu": 98.7,
                        "memory": 95.3,
                        "latency_ms": 42.0,
                        "server": "prod-server-011",
                        "error": "ERR-1000",
                        "metric": 99.4,
                        "body": "BLOB_SHOULD_STAY_OUT ".repeat(25)
                    })
                } else {
                    json!({
                        "status": "healthy",
                        "cpu": 22.0 + (i % 4) as f64,
                        "memory": 51.0 + (i % 3) as f64,
                        "latency_ms": 10.0,
                        "server": format!("prod-server-{i:03}")
                    })
                }
            })
            .collect();
        let raw = serde_json::to_string(&items).unwrap();
        let text = filter_json_array(&raw).expect("compacts array");
        assert!(text.len() < raw.len(), "{text}");
        assert!(
            text.contains("[11]") && text.contains("prod-server-011"),
            "{text}"
        );
        assert!(
            text.contains("ERR-1000") && text.contains("metric=99.4"),
            "{text}"
        );
        assert!(!text.contains("BLOB_SHOULD_STAY_OUT"), "{text}");
    }

    #[test]
    fn json_envelope_multi_array_shallow_tree_and_primitive_arrays() {
        let mk_rows = |prefix: &str, err_idx: Option<usize>| -> Vec<Value> {
            (0..20)
                .map(|i| {
                    let is_err = err_idx == Some(i);
                    json!({
                        "id": format!("{prefix}-{i:02}"),
                        "level": if is_err { "ERROR" } else { "INFO" },
                        "message": if is_err {
                            format!("{prefix} critical failure at row {i}")
                        } else {
                            format!("{prefix} steady background step {i} completed ok")
                        }
                    })
                })
                .collect()
        };
        let multi = json!({
            "meta": {"env": "prod", "region": "eu-west-1"},
            "pods": mk_rows("pod", None),
            "events": mk_rows("evt", Some(10)),
            "nodes": mk_rows("node", None),
        });
        let raw = serde_json::to_string(&multi).unwrap();
        let text = filter_json_array(&raw).expect("compacts 3-array envelope");
        assert!(text.len() * 2 < raw.len(), "{text}");
        assert!(
            text.contains("json envelope (events, nodes, pods): 60 items across 3 arrays"),
            "{text}"
        );
        assert!(text.contains("envelope: meta={\"env\":\"prod\""), "{text}");
        assert!(text.contains("evt critical failure at row 10"), "{text}");

        // Fail closed when one sibling array fails uniformity.
        let mut mixed_multi = multi.clone();
        mixed_multi["events"].as_array_mut().unwrap()[5] =
            json!({"unrelated_alpha": 1, "unrelated_beta": 2, "unrelated_gamma": 3});
        assert!(filter_json_array(&serde_json::to_string(&mixed_multi).unwrap()).is_none());

        // Fail closed on secrets inside multi-array envelope.
        let secret_raw = raw.replace(
            "evt steady background step 1 completed ok",
            "ghp_1234567890abcdef1234567890abcdef",
        );
        assert!(filter_json_array(&secret_raw).is_none());

        // Shallow children tree renders nested entry count and depth-2 child counts.
        let tree_children: Vec<Value> = (0..24)
            .map(|i| {
                if i == 0 {
                    json!({
                        "name": "src",
                        "path": "repo/src",
                        "type": "directory",
                        "children": [
                            {"name": "core", "path": "repo/src/core", "type": "directory", "children": [
                                {"name": "lib.rs", "path": "repo/src/core/lib.rs", "type": "file"},
                                {"name": "run.rs", "path": "repo/src/core/run.rs", "type": "file"}
                            ]},
                            {"name": "main.rs", "path": "repo/src/main.rs", "type": "file"}
                        ]
                    })
                } else {
                    json!({"name": format!("mod_{i}"), "path": format!("repo/mod_{i}"), "type": "file"})
                }
            })
            .collect();
        let tree_raw =
            serde_json::to_string(&json!({"root": "repo", "children": tree_children})).unwrap();
        let tree_text = filter_json_array(&tree_raw).expect("compacts tree");
        assert!(tree_text.len() * 2 < tree_raw.len(), "{tree_text}");
        assert!(tree_text.contains("tree: 4 nested entries"), "{tree_text}");
        assert!(
            tree_text.contains("children=[core/ (2),main.rs]"),
            "{tree_text}"
        );

        // Primitive string array, number array, mixed 3-array envelope, and heterogeneous fail-closed.
        let strings: Vec<String> = (0..100)
            .map(|i| {
                if i == 40 || i == 80 {
                    format!("GET /api/endpoint_{i} 500 error: internal server error")
                } else {
                    format!("GET /api/endpoint_{i} 200 OK")
                }
            })
            .collect();
        let s_raw = serde_json::to_string(&strings).unwrap();
        let s_txt = filter_json_array(&s_raw).expect("compacts strings");
        assert!(s_txt.len() * 2 < s_raw.len(), "{s_txt}");
        assert!(s_txt.contains("json array: 100 strings"), "{s_txt}");
        assert!(
            s_txt.contains("/api/endpoint_40 500 error")
                && s_txt.contains("/api/endpoint_80 500 error"),
            "{s_txt}"
        );

        let mut nums: Vec<f64> = (0..200).map(|i| 40.12345 + (i % 7) as f64).collect();
        nums[50] = 999.9;
        nums[150] = -500.0;
        let n_raw = serde_json::to_string(&nums).unwrap();
        let n_txt = filter_json_array(&n_raw).expect("compacts numbers");
        assert!(n_txt.len() * 2 < n_raw.len(), "{n_txt}");
        assert!(n_txt.contains("json array: 200 numbers"), "{n_txt}");
        assert!(
            n_txt.contains("summary: min=-500") && n_txt.contains("999.9"),
            "{n_txt}"
        );

        let obj_rows: Vec<Value> = (0..25)
            .map(|i| {
                json!({
                    "id": i,
                    "score": 0.9,
                    "path": format!("src/mod_{i}.rs"),
                    "status": if i == 12 { "error" } else { "ok" }
                })
            })
            .collect();
        let m_raw = serde_json::to_string(&json!({
            "metadata": {"total": 325, "query": "benchmark test"},
            "search_results": obj_rows,
            "log_entries": strings,
            "metrics": nums,
        }))
        .unwrap();
        let m_txt = filter_json_array(&m_raw).expect("compacts mixed 3-array envelope");
        assert!(m_txt.len() * 2 < m_raw.len(), "{m_txt}");
        assert!(
            m_txt.contains(
                "json envelope (log_entries, metrics, search_results): 325 items across 3 arrays"
            ),
            "{m_txt}"
        );
        assert!(
            m_txt.contains("/api/endpoint_40 500 error") && m_txt.contains("999.9"),
            "{m_txt}"
        );

        let mut hetero: Vec<Value> = (0..20).map(|i| json!({"id": i, "status": "ok"})).collect();
        hetero.extend((0..20).map(|i| Value::String(format!("log line {i} ok"))));
        hetero.extend((0..20).map(|i| json!(10.0 + i as f64)));
        assert!(filter_json_array(&serde_json::to_string(&hetero).unwrap()).is_none());
    }
}
