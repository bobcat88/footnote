use super::*;

/// Compact uniform CSV, TSV, Markdown pipe tables, or fixed-width CLI tables through the same
/// anomaly-preserving path as uniform JSON object arrays (`compact_json_array_section`, #405).
#[must_use]
pub fn filter_tabular(raw: &str) -> Option<String> {
    if raw.len() <= JSON_ARRAY_MIN_BYTES || contains_secrets(raw) {
        return None;
    }
    let non_empty: Vec<&str> = raw
        .lines()
        .map(|l| l.trim_end_matches('\r').trim_end())
        .filter(|l| !l.trim().is_empty())
        .collect();
    if non_empty.len() < 11 {
        return None;
    }
    let first = non_empty[0].trim_start_matches('\u{feff}').trim_start();
    if first.starts_with("diff --git ")
        || first.starts_with("commit ")
        || first.starts_with('{')
        || first.starts_with('[')
    {
        return None;
    }
    let (fmt, rows) = parse_markdown_table(&non_empty)
        .or_else(|| parse_delimited_table(&non_empty, '\t', "tsv"))
        .or_else(|| parse_delimited_table(&non_empty, ',', "csv"))
        .or_else(|| parse_fixed_width_table(&non_empty))?;
    let sec = compact_json_array_section(&rows, JSON_ARRAY_MAX_ANOMALIES)?;
    let mut out = Vec::with_capacity(sec.lines.len() + 1);
    out.push(format!("table ({fmt}): {}", sec.descriptor));
    out.extend(sec.lines);
    let rendered = out.join("\n");
    (rendered.len() < raw.len()).then_some(rendered)
}

pub(super) fn normalize_table_keys(headers: &[String]) -> Option<Vec<String>> {
    if !(2..=32).contains(&headers.len()) {
        return None;
    }
    let mut keys = Vec::with_capacity(headers.len());
    for (idx, h) in headers.iter().enumerate() {
        let mut norm = String::with_capacity(h.len());
        let mut prev_us = false;
        for ch in h.trim().chars() {
            if ch.is_ascii_alphanumeric() {
                norm.push(ch.to_ascii_lowercase());
                prev_us = false;
            } else if !prev_us && !norm.is_empty() {
                norm.push('_');
                prev_us = true;
            }
        }
        while norm.ends_with('_') {
            norm.pop();
        }
        if norm.is_empty() {
            norm = format!("col_{idx}");
        }
        if keys.contains(&norm) {
            norm = format!("{norm}_{idx}");
        }
        keys.push(norm);
    }
    Some(keys)
}

#[must_use]
pub(super) fn tabular_cell_to_json(raw: &str) -> Value {
    let s = raw.trim();
    if s.is_empty() {
        return Value::String(String::new());
    }
    let leading_zero = s.len() > 1 && s.starts_with('0') && !s.starts_with("0.");
    if !leading_zero {
        if let Ok(n) = s.parse::<i64>() {
            return Value::Number(n.into());
        }
        if let Ok(f) = s.parse::<f64>()
            && f.is_finite()
            && let Some(num) = serde_json::Number::from_f64(f)
        {
            return Value::Number(num);
        }
    }
    Value::String(s.to_string())
}

pub(super) fn build_tabular_rows(keys: &[String], raw_rows: Vec<Vec<String>>) -> Vec<Value> {
    raw_rows
        .into_iter()
        .map(|cells| {
            let mut map = serde_json::Map::with_capacity(keys.len());
            for (k, v) in keys.iter().zip(cells) {
                map.insert(k.clone(), tabular_cell_to_json(&v));
            }
            Value::Object(map)
        })
        .collect()
}

pub(super) fn is_valid_table_header(h: &str, reject_colon: bool) -> bool {
    let t = h.trim();
    !t.is_empty()
        && t.len() <= 40
        && !t.contains(['{', '}', ';', '(', ')', '|'])
        && !t.contains("=>")
        && (!reject_colon || !t.contains(':'))
}

pub(super) fn split_markdown_pipe_cells(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if !t.contains('|') {
        return None;
    }
    let inner = t.strip_prefix('|').unwrap_or(t);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let cells: Vec<String> = inner.split('|').map(|c| c.trim().to_string()).collect();
    (cells.len() >= 2).then_some(cells)
}

pub(super) fn is_markdown_separator(cells: &[String]) -> bool {
    cells.iter().all(|c| {
        let t = c.trim();
        !t.is_empty() && t.contains('-') && t.chars().all(|ch| matches!(ch, '-' | ':' | ' '))
    })
}

pub(super) fn parse_markdown_table(lines: &[&str]) -> Option<(&'static str, Vec<Value>)> {
    if lines.len() < 12 {
        return None;
    }
    let headers = split_markdown_pipe_cells(lines[0].trim_start_matches('\u{feff}'))?;
    if !headers.iter().all(|h| is_valid_table_header(h, true)) {
        return None;
    }
    let sep = split_markdown_pipe_cells(lines[1])?;
    if sep.len() != headers.len() || !is_markdown_separator(&sep) {
        return None;
    }
    let keys = normalize_table_keys(&headers)?;
    let mut parsed = Vec::with_capacity(lines.len() - 2);
    for &line in &lines[2..] {
        let row = split_markdown_pipe_cells(line)?;
        if row.len() != keys.len() {
            return None;
        }
        parsed.push(row);
    }
    (parsed.len() >= 10).then(|| ("markdown", build_tabular_rows(&keys, parsed)))
}

pub(super) fn parse_delimited_row(line: &str, delim: char) -> Vec<String> {
    if delim == '\t' || !line.contains('"') {
        return line.split(delim).map(|c| c.trim().to_string()).collect();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                let _ = chars.next();
                cur.push('"');
            }
            '"' => in_quotes = !in_quotes,
            c if c == delim && !in_quotes => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            c => cur.push(c),
        }
    }
    out.push(cur.trim().to_string());
    out
}

pub(super) fn parse_delimited_table(
    lines: &[&str],
    delim: char,
    fmt: &'static str,
) -> Option<(&'static str, Vec<Value>)> {
    if lines.len() < 13 {
        return None;
    }
    let head = lines[0].trim_start_matches('\u{feff}');
    if !head.contains(delim) || head.contains(['|', '{', '}', ';']) {
        return None;
    }
    let headers = parse_delimited_row(head, delim);
    if !headers
        .iter()
        .all(|h| is_valid_table_header(h, delim == ','))
    {
        return None;
    }
    let keys = normalize_table_keys(&headers)?;
    let mut parsed = Vec::with_capacity(lines.len() - 1);
    for &line in &lines[1..] {
        let row = parse_delimited_row(line, delim);
        if row.len() != keys.len() {
            return None;
        }
        parsed.push(row);
    }
    (parsed.len() >= 12).then(|| (fmt, build_tabular_rows(&keys, parsed)))
}

pub(super) fn split_ws_runs(line: &str) -> Vec<(usize, &str)> {
    let mut runs = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() {
            if bytes[i] == b' ' && i + 1 < bytes.len() && bytes[i + 1] == b' ' {
                break;
            }
            i += 1;
        }
        let slice = line[start..i].trim_end();
        if !slice.is_empty() {
            runs.push((start, slice));
        }
    }
    runs
}

pub(super) fn slice_fixed_width_by_starts(line: &str, starts: &[usize]) -> Option<Vec<String>> {
    if starts.len() < 3 || !line.is_ascii() {
        return None;
    }
    let len = line.len();
    if len <= *starts.last()? {
        return None;
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let s = starts[idx].min(len);
        let e = starts.get(idx + 1).copied().unwrap_or(len).min(len);
        let cell = line[s..e].trim();
        if cell.is_empty() {
            return None;
        }
        out.push(cell.to_string());
    }
    Some(out)
}

pub(super) fn parse_fixed_width_table(lines: &[&str]) -> Option<(&'static str, Vec<Value>)> {
    if lines.len() < 13 {
        return None;
    }
    let head = lines[0].trim_start_matches('\u{feff}');
    if head.contains([':', ';', '{', '}', '(', ')', '=', '"', '\'', ',', '|']) {
        return None;
    }
    let hdr_runs = split_ws_runs(head);
    if !(3..=20).contains(&hdr_runs.len()) {
        return None;
    }
    let upper_cli = hdr_runs
        .iter()
        .filter(|(_, h)| {
            h.len() <= 28
                && h.bytes().any(|b| b.is_ascii_uppercase())
                && h.bytes().all(|b| {
                    b.is_ascii_uppercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'_' | b'-' | b'/' | b'%' | b'#' | b' ')
                })
        })
        .count();
    if upper_cli * 4 < hdr_runs.len() * 3 {
        return None;
    }
    let starts: Vec<usize> = hdr_runs.iter().map(|(s, _)| *s).collect();
    let headers: Vec<String> = hdr_runs.iter().map(|(_, h)| (*h).to_string()).collect();
    let keys = normalize_table_keys(&headers)?;

    let mut parsed = Vec::with_capacity(lines.len() - 1);
    for &line in &lines[1..] {
        let runs = split_ws_runs(line);
        if runs.len() == keys.len() {
            parsed.push(runs.into_iter().map(|(_, v)| v.to_string()).collect());
        } else {
            parsed.push(slice_fixed_width_by_starts(line, &starts)?);
        }
    }
    (parsed.len() >= 12).then(|| ("fixed-width", build_tabular_rows(&keys, parsed)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn tabular_csv_markdown_and_fixed_width_preserve_anomalies_and_guard_secrets() {
        let csv = "id,service,region,status,latency_ms\n".to_string()
            + &(0..120)
                .map(|i| {
                    let st = if i == 60 { "ERROR_TIMEOUT" } else { "ok" };
                    let lat = if i == 75 { 9850 } else { 12 + (i % 5) };
                    format!("{i},billing-api,eu-west-1,{st},{lat}")
                })
                .collect::<Vec<_>>()
                .join("\n");
        let csv_txt = filter_tabular(&csv).expect("compacts csv");
        assert!(csv_txt.len() < csv.len(), "{csv_txt}");
        assert!(csv_txt.contains("table (csv): 120 items"), "{csv_txt}");
        assert!(
            csv_txt.contains("ERROR_TIMEOUT") && csv_txt.contains("9850"),
            "{csv_txt}"
        );

        let md = "| id | worker | status | latency |\n|---|---|---|---|\n".to_string()
            + &(0..100)
                .map(|i| {
                    let st = if i == 45 { "FAIL" } else { "pass" };
                    let lat = if i == 65 { 4200 } else { 20 + (i % 4) };
                    format!("| {i} | idx-{i} | {st} | {lat} |")
                })
                .collect::<Vec<_>>()
                .join("\n");
        let md_txt = filter_tabular(&md).expect("compacts markdown");
        assert!(md_txt.len() < md.len(), "{md_txt}");
        assert!(md_txt.contains("table (markdown): 100 items"), "{md_txt}");
        assert!(
            md_txt.contains("FAIL") && md_txt.contains("4200"),
            "{md_txt}"
        );

        let kubectl = "NAME                            READY   STATUS             RESTARTS   AGE\n"
            .to_string()
            + &(0..120)
                .map(|i| {
                    if i == 88 {
                        format!(
                            "{:<32}0/1     CrashLoopBackOff   14         2m",
                            format!("api-pod-{i}")
                        )
                    } else {
                        format!(
                            "{:<32}1/1     Running            0          14d",
                            format!("api-pod-{i}")
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
        let k_txt = filter_tabular(&kubectl).expect("compacts fixed-width");
        assert!(k_txt.len() < kubectl.len(), "{k_txt}");
        assert!(k_txt.contains("table (fixed-width): 120 items"), "{k_txt}");
        assert!(
            k_txt.contains("CrashLoopBackOff") && k_txt.contains("api-pod-88"),
            "{k_txt}"
        );

        let sec_csv = csv.replace("eu-west-1", "token=ghp_1234567890abcdef1234567890abcdef");
        assert!(filter_tabular(&sec_csv).is_none());
    }

    #[test]
    fn fixed_width_table_fails_closed_on_interleaved_error_line() {
        let mut lines = vec![
            "NAME                            READY   STATUS             RESTARTS   AGE".to_string(),
        ];
        for i in 0..40 {
            if i == 20 {
                lines.push(
                    "Error from server (Forbidden): pods \"secret\" is forbidden".to_string(),
                );
            }
            lines.push(format!(
                "{:<32}1/1     Running            0          14d",
                format!("api-pod-{i}")
            ));
        }
        let raw = lines.join("\n");
        assert!(filter_tabular(&raw).is_none());
        let out = filter_output(CommandFamily::Generic, None, &raw);
        assert!(
            out.contains("Error from server (Forbidden): pods \"secret\" is forbidden"),
            "{out}"
        );
    }
}
