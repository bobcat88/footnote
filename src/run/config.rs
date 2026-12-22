use super::*;

/// Lossless-preserving structured configuration compactor for multi-document YAML (`---`),
/// INI/TOML sections, and large single-document YAML (#405). Fails closed on code, diffs, and secrets.
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub fn filter_structured_config(raw: &str) -> Option<String> {
    if raw.len() <= JSON_ARRAY_MIN_BYTES {
        return None;
    }
    filter_structured_config_with_secret_flag(raw, contains_secrets(raw))
}

pub(super) fn filter_structured_config_with_secret_flag(
    raw: &str,
    has_secrets: bool,
) -> Option<String> {
    if raw.len() <= JSON_ARRAY_MIN_BYTES || has_secrets {
        return None;
    }
    let trimmed_start = raw.trim_start();
    let first_non_empty = trimmed_start.lines().next().unwrap_or("").trim();
    if trimmed_start.starts_with("<!doctype")
        || trimmed_start.starts_with("<!DOCTYPE")
        || trimmed_start.starts_with("<html")
        || trimmed_start.starts_with('{')
        || (trimmed_start.starts_with('[') && parse_section_header(first_non_empty).is_none())
        || raw.contains("diff --git ")
    {
        return None;
    }
    let lines: Vec<&str> = raw
        .lines()
        .map(|l| l.trim_end_matches('\r').trim_end())
        .collect();
    let non_empty: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if non_empty.len() < 12 || looks_like_source_code_or_diff(&non_empty) {
        return None;
    }
    let rendered = fold_multidoc_yaml(&lines)
        .or_else(|| fold_ini_or_toml(&lines))
        .or_else(|| fold_large_yaml(raw.len(), &lines, &non_empty))?;
    (rendered.len() < raw.len()).then_some(rendered)
}

pub(super) fn looks_like_source_code_or_diff(non_empty: &[&str]) -> bool {
    if non_empty
        .iter()
        .take(25)
        .any(|l| l.starts_with("@@ ") || l.starts_with("<<<<<<<") || l.starts_with("======="))
    {
        return true;
    }
    let mut top_decls = 0usize;
    let mut code_punct = 0usize;
    let mut search_hits = 0usize;
    for &l in non_empty {
        let t = l.trim();
        if !l.starts_with(' ')
            && !l.starts_with('\t')
            && [
                "fn ",
                "pub fn ",
                "pub struct ",
                "struct ",
                "enum ",
                "impl ",
                "use ",
                "def ",
                "class ",
                "function ",
                "export ",
                "import ",
                "package ",
                "interface ",
            ]
            .iter()
            .any(|kw| t.starts_with(kw))
        {
            top_decls += 1;
        }
        if t.ends_with('{') || t.ends_with("};") || t.ends_with(");") {
            code_punct += 1;
        }
        if split_path_line(t).is_some() {
            search_hits += 1;
        }
    }
    top_decls >= 3 || code_punct * 5 >= non_empty.len() || search_hits * 4 >= non_empty.len()
}

#[must_use]
pub(super) fn yaml_key_value(line: &str) -> Option<(usize, &str, &str)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let trimmed = line[indent..].trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let body = trimmed
        .strip_prefix("- ")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let colon = body.find(':')?;
    let key = body[..colon].trim();
    if key.is_empty() || key.contains([' ', '\t', '{', '}', '[', ']']) || key.starts_with("http") {
        return None;
    }
    let after = &body[colon + 1..];
    if !after.is_empty() && !after.starts_with(' ') {
        return None;
    }
    let val = after.trim();
    Some((indent, key, val))
}

pub(super) struct YamlDoc<'a> {
    stripped: Vec<&'a str>,
    leaves: Vec<(String, String)>,
    kind: String,
    label: String,
    has_marker: bool,
}

pub(super) fn is_identifier_leaf(path: &str, distinct_count: usize, group_len: usize) -> bool {
    let last = path.rsplit('.').next().unwrap_or(path);
    matches!(last, "name" | "id" | "uid" | "hostname") && distinct_count * 5 >= group_len * 4
}

pub(super) fn fold_multidoc_yaml(lines: &[&str]) -> Option<String> {
    let mut raw_docs: Vec<&[&str]> = Vec::new();
    let mut start = 0usize;
    for (idx, &l) in lines.iter().enumerate() {
        if l.trim() == "---" {
            if idx > start {
                raw_docs.push(&lines[start..idx]);
            }
            start = idx + 1;
        }
    }
    if start < lines.len() {
        raw_docs.push(&lines[start..]);
    }
    let docs: Vec<YamlDoc<'_>> = raw_docs
        .into_iter()
        .filter_map(|chunk| {
            let stripped: Vec<&str> = chunk
                .iter()
                .copied()
                .filter(|l| {
                    let t = l.trim();
                    !t.is_empty() && !t.starts_with('#')
                })
                .collect();
            if stripped.len() < 3 {
                return None;
            }
            let mut stack: Vec<(usize, String)> = Vec::new();
            let mut leaves: Vec<(String, String)> = Vec::new();
            let mut api_version = "";
            let mut kind = "";
            let mut meta_name = "";
            let mut has_marker = false;
            for &l in &stripped {
                if is_important_line(l) {
                    has_marker = true;
                }
                if let Some((indent, k, v)) = yaml_key_value(l) {
                    while let Some((top_ind, _)) = stack.last() {
                        if *top_ind >= indent {
                            stack.pop();
                        } else {
                            break;
                        }
                    }
                    stack.push((indent, k.to_string()));
                    let full_path: String = stack
                        .iter()
                        .map(|(_, seg)| seg.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    if full_path == "apiVersion" {
                        api_version = v;
                    } else if full_path == "kind" {
                        kind = v;
                    } else if full_path == "metadata.name" || (meta_name.is_empty() && k == "name")
                    {
                        meta_name = v;
                    }
                    if !v.is_empty() && !matches!(v, "|" | ">" | "|-" | ">-") {
                        leaves.push((full_path, v.to_string()));
                    }
                }
            }
            if leaves.len() < 2 {
                return None;
            }
            let doc_kind = if !kind.is_empty() {
                if api_version.is_empty() {
                    kind.to_string()
                } else {
                    format!("{api_version}/{kind}")
                }
            } else {
                leaves[0].0.clone()
            };
            let label = if !meta_name.is_empty() {
                meta_name.to_string()
            } else {
                format!("doc-{}", leaves.len())
            };
            Some(YamlDoc {
                stripped,
                leaves,
                kind: doc_kind,
                label,
                has_marker,
            })
        })
        .collect();

    if docs.len() < 6 {
        return None;
    }

    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, d) in docs.iter().enumerate() {
        groups.entry(d.kind.as_str()).or_default().push(i);
    }
    let mut keep = vec![false; docs.len()];
    let mut has_foldable_group = false;
    let mut omission_note: BTreeMap<usize, String> = BTreeMap::new();

    for (gk, idxs) in &groups {
        if idxs.len() < 6 {
            for &i in idxs {
                keep[i] = true;
            }
            continue;
        }
        has_foldable_group = true;
        let mut counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        let mut distinct: BTreeMap<&str, std::collections::BTreeSet<&str>> = BTreeMap::new();
        for &di in idxs {
            for (p, v) in &docs[di].leaves {
                *counts.entry((p.as_str(), v.as_str())).or_default() += 1;
                distinct.entry(p.as_str()).or_default().insert(v.as_str());
            }
        }
        let mut anom_flags = Vec::new();
        for (pos, &di) in idxs.iter().enumerate() {
            if pos < 2 || pos + 1 >= idxs.len() {
                keep[di] = true;
                continue;
            }
            let is_anom = docs[di].has_marker
                || docs[di].leaves.iter().any(|(p, v)| {
                    let dist_n = distinct
                        .get(p.as_str())
                        .map_or(0, std::collections::BTreeSet::len);
                    let cnt = counts.get(&(p.as_str(), v.as_str())).copied().unwrap_or(0);
                    !is_identifier_leaf(p.as_str(), dist_n, idxs.len()) && cnt * 4 < idxs.len()
                });
            if is_anom {
                anom_flags.push(di);
            }
        }
        for di in anom_flags.into_iter().take(JSON_ARRAY_MAX_ANOMALIES) {
            keep[di] = true;
        }
        let mut pos = 0usize;
        while pos < idxs.len() {
            if keep[idxs[pos]] {
                pos += 1;
                continue;
            }
            let start_pos = pos;
            while pos < idxs.len() && !keep[idxs[pos]] {
                pos += 1;
            }
            let omitted = pos - start_pos;
            let first_lbl = &docs[idxs[start_pos]].label;
            let last_lbl = &docs[idxs[pos - 1]].label;
            omission_note.insert(
                idxs[start_pos],
                format!("# [... {omitted} similar {gk} docs omitted: {first_lbl}..{last_lbl} ...]"),
            );
        }
    }

    if !has_foldable_group {
        return None;
    }

    let mut out = Vec::new();
    for (i, d) in docs.iter().enumerate() {
        if keep[i] {
            out.push("---".to_string());
            for &l in &d.stripped {
                out.push(l.to_string());
            }
        } else if let Some(note) = omission_note.get(&i) {
            out.push(note.clone());
        }
    }
    Some(out.join("\n"))
}

pub(super) fn parse_section_header(trimmed: &str) -> Option<&str> {
    if trimmed.starts_with("#[") || trimmed.contains(['=', ';']) {
        return None;
    }
    if trimmed.starts_with("[[") && trimmed.ends_with("]]") && trimmed.len() > 4 {
        let inner = trimmed[2..trimmed.len() - 2].trim();
        return (!inner.is_empty()).then_some(trimmed);
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
        let inner = trimmed[1..trimmed.len() - 1].trim();
        if !inner.is_empty() && !inner.contains(['[', ']']) {
            return Some(trimmed);
        }
    }
    None
}

pub(super) fn compact_toml_multiline_arrays(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let cur = lines[i];
        let trimmed = cur.trim();
        if let Some((lhs, rhs)) = trimmed.split_once('=')
            && rhs.trim() == "["
        {
            let indent_len = cur.bytes().take_while(|&b| b == b' ').count();
            let mut j = i + 1;
            let mut elems = Vec::new();
            let mut ok = true;
            while j < lines.len() {
                let lt = lines[j].trim();
                if lt == "]" {
                    break;
                }
                if lt.is_empty() || lt.starts_with('#') {
                    j += 1;
                    continue;
                }
                if lt.contains(['{', '}', '=']) {
                    ok = false;
                    break;
                }
                let item = lt.trim_end_matches(',').trim();
                if !item.is_empty() {
                    elems.push(item);
                }
                j += 1;
            }
            if ok && j < lines.len() && lines[j].trim() == "]" && elems.len() >= 3 {
                let joined = format!(
                    "{}{} = [{}]",
                    &cur[..indent_len],
                    lhs.trim(),
                    elems.join(", ")
                );
                if joined.len() <= 180 {
                    out.push(joined);
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(cur.to_string());
        i += 1;
    }
    out
}

pub(super) struct IniSection {
    header: String,
    lines: Vec<String>,
    kvs: Vec<(String, String)>,
    sorted_keys: Vec<String>,
    has_marker: bool,
}

pub(super) fn fold_ini_or_toml(lines: &[&str]) -> Option<String> {
    let non_empty: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let mut hdr_count = 0usize;
    let mut cfg_like = 0usize;
    for &l in &non_empty {
        let t = l.trim();
        if parse_section_header(t).is_some() {
            hdr_count += 1;
            cfg_like += 1;
        } else if t.starts_with('#')
            || t.starts_with(';')
            || t.contains('=')
            || t.starts_with(['"', '\'', ']', '}'])
        {
            cfg_like += 1;
        }
    }
    if hdr_count < 2 || cfg_like * 100 < non_empty.len() * 45 {
        return None;
    }

    let mut preamble: Vec<&str> = Vec::new();
    let mut raw_sections: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut cur_hdr: Option<&str> = None;
    let mut cur_body: Vec<&str> = Vec::new();

    for &l in lines {
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if let Some(hdr) = parse_section_header(t) {
            if let Some(prev) = cur_hdr {
                raw_sections.push((prev, std::mem::take(&mut cur_body)));
            }
            cur_hdr = Some(hdr);
        } else if cur_hdr.is_some() {
            cur_body.push(l);
        } else {
            preamble.push(l);
        }
    }
    if let Some(prev) = cur_hdr {
        raw_sections.push((prev, cur_body));
    }

    let sections: Vec<IniSection> = raw_sections
        .into_iter()
        .map(|(hdr, body)| {
            let compacted = compact_toml_multiline_arrays(&body);
            let mut kvs = Vec::new();
            let mut keys = Vec::new();
            let mut has_marker = false;
            for line in &compacted {
                if is_important_line(line) {
                    has_marker = true;
                }
                if let Some((k, v)) = line.trim().split_once('=') {
                    let ks = k.trim().to_string();
                    let vs = v.trim().to_string();
                    if !ks.is_empty() && !keys.contains(&ks) {
                        keys.push(ks.clone());
                    }
                    kvs.push((ks, vs));
                }
            }
            keys.sort();
            IniSection {
                header: hdr.to_string(),
                lines: compacted,
                kvs,
                sorted_keys: keys,
                has_marker,
            }
        })
        .collect();

    let mut groups: BTreeMap<&[String], Vec<usize>> = BTreeMap::new();
    for (idx, sec) in sections.iter().enumerate() {
        if !sec.sorted_keys.is_empty() && !sec.header.starts_with("[[") {
            groups
                .entry(sec.sorted_keys.as_slice())
                .or_default()
                .push(idx);
        }
    }

    let mut keep = vec![true; sections.len()];
    let mut omission_note: BTreeMap<usize, String> = BTreeMap::new();

    for (key_sig, idxs) in groups {
        if idxs.len() < 6 {
            continue;
        }
        let mut modal_defaults: Vec<(String, String)> = Vec::new();
        for k in key_sig {
            let mut freq: BTreeMap<&str, usize> = BTreeMap::new();
            for &si in &idxs {
                if let Some((_, val)) = sections[si].kvs.iter().find(|(kk, _)| kk == k) {
                    *freq.entry(val.as_str()).or_default() += 1;
                }
            }
            if let Some((best_v, best_cnt)) = freq.into_iter().max_by_key(|(_, c)| *c)
                && best_cnt * 4 >= idxs.len() * 3
            {
                modal_defaults.push((k.clone(), best_v.to_string()));
            }
        }
        if modal_defaults.is_empty() {
            continue;
        }
        for &si in &idxs {
            keep[si] = false;
        }
        let mut anoms = Vec::new();
        for (pos, &si) in idxs.iter().enumerate() {
            if pos < 2 || pos + 1 >= idxs.len() {
                keep[si] = true;
                continue;
            }
            let dev = sections[si].has_marker
                || modal_defaults.iter().any(|(dk, dv)| {
                    sections[si]
                        .kvs
                        .iter()
                        .find(|(kk, _)| kk == dk)
                        .is_some_and(|(_, sv)| sv != dv)
                });
            if dev {
                anoms.push(si);
            }
        }
        for si in anoms.into_iter().take(JSON_ARRAY_MAX_ANOMALIES) {
            keep[si] = true;
        }
        let defaults_str: String = modal_defaults
            .iter()
            .take(5)
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut pos = 0usize;
        while pos < idxs.len() {
            if keep[idxs[pos]] {
                pos += 1;
                continue;
            }
            let start_pos = pos;
            while pos < idxs.len() && !keep[idxs[pos]] {
                pos += 1;
            }
            let omitted = pos - start_pos;
            omission_note.insert(
                idxs[start_pos],
                format!(
                    "# [... {omitted} similar sections omitted: {}..{} ({defaults_str}) ...]",
                    sections[idxs[start_pos]].header,
                    sections[idxs[pos - 1]].header
                ),
            );
        }
    }

    let mut out = Vec::new();
    for p in preamble {
        out.push(p.to_string());
    }
    for (idx, sec) in sections.iter().enumerate() {
        if keep[idx] {
            out.push(sec.header.clone());
            out.extend(sec.lines.iter().cloned());
        } else if let Some(note) = omission_note.get(&idx) {
            out.push(note.clone());
        }
    }
    Some(out.join("\n"))
}

pub(super) fn is_yaml_structural_key(trimmed: &str) -> bool {
    const KEEP_KEYS: &[&str] = &[
        "stage:",
        "stages:",
        "image:",
        "needs:",
        "extends:",
        "rules:",
        "only:",
        "except:",
        "when:",
        "allow_failure:",
        "variables:",
        "artifacts:",
        "cache:",
        "services:",
        "tags:",
        "environment:",
        "script:",
        "before_script:",
        "after_script:",
        "trigger:",
        "timeout:",
        "retry:",
    ];
    KEEP_KEYS.iter().any(|k| trimmed.starts_with(k))
}

pub(super) fn fold_large_yaml(
    raw_len: usize,
    lines: &[&str],
    non_empty: &[&str],
) -> Option<String> {
    if raw_len <= 6 * 1024 || non_empty.len() <= 60 {
        return None;
    }
    let mut top_keys = 0usize;
    let mut yaml_lines = 0usize;
    let mut toml_hdrs = 0usize;
    for &l in non_empty {
        let t = l.trim();
        if parse_section_header(t).is_some() {
            toml_hdrs += 1;
        }
        if l.starts_with(' ') || l.starts_with('#') || t.starts_with("- ") {
            yaml_lines += 1;
        } else if let Some((indent, _, _)) = yaml_key_value(l) {
            yaml_lines += 1;
            if indent == 0 {
                top_keys += 1;
            }
        }
    }
    if toml_hdrs >= 2 || top_keys < 4 || yaml_lines * 2 < non_empty.len() {
        return None;
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent == 0
            || is_yaml_structural_key(trimmed)
            || yaml_key_value(line).is_some()
            || is_important_line(line)
        {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        let mut j = i;
        let mut run = Vec::new();
        while j < lines.len() {
            let lj = lines[j];
            let tj = lj.trim();
            if tj.is_empty() || tj.starts_with('#') {
                j += 1;
                continue;
            }
            let ind_j = lj.bytes().take_while(|&b| b == b' ').count();
            if ind_j == 0 || is_yaml_structural_key(tj) || yaml_key_value(lj).is_some() {
                break;
            }
            run.push(lj);
            j += 1;
        }
        if run.len() <= 5 {
            for r in run {
                out.push(r.to_string());
            }
        } else {
            let pad = &run[0][..run[0].bytes().take_while(|&b| b == b' ').count()];
            let mut omitted = 0usize;
            for (k, r) in run.iter().enumerate() {
                if k < 2 || k + 1 == run.len() || is_important_line(r) {
                    out.push((*r).to_string());
                } else {
                    omitted += 1;
                }
            }
            if omitted > 0 {
                out.push(format!(
                    "{pad}# [... {omitted} script/body lines omitted ...]"
                ));
            }
        }
        i = j;
    }
    Some(out.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn structured_configs_fold_repetitive_blocks_and_guard_secrets() {
        let mut k8s = String::new();
        for i in 0..18 {
            let img = if i == 11 {
                "ghcr.io/org/svc:BROKEN_DIGEST_999"
            } else {
                "ghcr.io/org/svc:v1.2.3"
            };
            let reps = if i == 11 { 0 } else { 3 };
            k8s.push_str(&format!(
                "---\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: svc-{i}\n# comment line\nspec:\n  replicas: {reps}\n  template:\n    spec:\n      containers:\n      - name: app\n        image: {img}\n"
            ));
        }
        let k8s_txt = filter_structured_config(&k8s).expect("compacts k8s yaml");
        assert!(k8s_txt.len() < k8s.len(), "{k8s_txt}");
        assert!(k8s_txt.contains("BROKEN_DIGEST_999"), "{k8s_txt}");
        assert!(
            k8s_txt.contains("svc-0") && k8s_txt.contains("svc-17"),
            "{k8s_txt}"
        );

        let ini = (0..45)
            .map(|i| {
                let q = if i == 14 {
                    "deadletter_error_queue"
                } else {
                    "default"
                };
                format!("# worker {i}\n[worker_{i}]\nthreads = 4\ntimeout_ms = 2500\nqueue = {q}\n")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let ini_txt = filter_structured_config(&ini).expect("compacts ini");
        assert!(ini_txt.len() < ini.len(), "{ini_txt}");
        assert!(ini_txt.contains("deadletter_error_queue"), "{ini_txt}");
        assert!(
            ini_txt.contains("[worker_0]") && ini_txt.contains("[worker_44]"),
            "{ini_txt}"
        );

        let sec_ini = ini.replace(
            "default",
            "Authorization: Bearer sk-ant-secret1234567890abcdef",
        );
        assert!(filter_structured_config(&sec_ini).is_none());
    }
}
