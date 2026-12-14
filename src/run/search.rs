use super::*;

pub(super) fn filter_search(raw: &str) -> String {
    let clean = strip_ansi(raw);
    if clean.lines().any(|line| {
        line == "--" || split_search_record(line).is_some_and(|(_, separator, _)| separator == '-')
    }) && clean
        .lines()
        .any(|line| split_search_record(line).is_some_and(|(_, separator, _)| separator == ':'))
    {
        return compact_search_context(&clean).unwrap_or_else(|| raw.to_string());
    }

    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut ungrouped: Vec<String> = Vec::new();

    for line in clean.lines() {
        if let Some((path, rest)) = split_path_line(line) {
            if !groups.contains_key(path) {
                order.push(path.to_string());
            }
            groups
                .entry(path.to_string())
                .or_default()
                .push(rest.to_string());
        } else if !line.trim().is_empty() {
            ungrouped.push(line.to_string());
        }
    }

    if groups.is_empty() {
        return filter_generic(raw);
    }

    let mut out = Vec::new();
    for path in &order {
        if let Some(hits) = groups.get(path) {
            out.push(path.clone());
            for hit in hits {
                out.push(hit.clone());
            }
        }
    }
    for u in ungrouped {
        out.push(u);
    }
    out.join("\n")
}

/// Path-prefixed grep context blocks have one path, consecutive line numbers,
/// and at least one match. Match rows supply the path for the shortened context rows.
pub(super) fn compact_search_context(raw: &str) -> Option<String> {
    let lines: Vec<_> = raw.lines().collect();
    let mut output = Vec::with_capacity(lines.len());
    let mut shortened = false;
    for (index, block) in lines.split(|line| *line == "--").enumerate() {
        let (block_path, _, _) = split_search_record(block.first()?)?;
        let mut previous: Option<u64> = None;
        let mut has_match = false;
        if index != 0 {
            output.push("--");
        }
        for line in block {
            let (path, separator, rest) = split_search_record(line)?;
            let number: u64 = rest.split_once(separator)?.0.parse().ok()?;
            if path != block_path
                || previous.is_some_and(|prev| prev.checked_add(1) != Some(number))
            {
                return None;
            }
            previous = Some(number);
            if separator == ':' {
                has_match = true;
                output.push(line);
            } else {
                shortened = true;
                output.push(rest);
            }
        }
        if !has_match {
            return None;
        }
    }
    shortened.then(|| output.join("\n"))
}

pub(super) fn split_search_record(line: &str) -> Option<(&str, char, &str)> {
    for (index, separator) in line.match_indices([':', '-']) {
        let separator = separator.as_bytes()[0];
        let rest = &line[index + 1..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if index > 0 && digits > 0 && rest.as_bytes().get(digits) == Some(&separator) {
            return Some((&line[..index], char::from(separator), rest));
        }
    }
    None
}

/// Split `path:line:rest` or `C:\path:line:rest` into `(&str path, &str "line:rest")`.
pub(super) fn split_path_line(line: &str) -> Option<(&str, &str)> {
    let start = if line.len() > 2 && line.as_bytes()[1] == b':' {
        2
    } else {
        0
    };
    let rel_colon = line[start..].find(':')?;
    let colon = start + rel_colon;
    let path = &line[..colon];
    if path.is_empty() || path.chars().any(char::is_whitespace) {
        return None;
    }
    let after = &line[colon + 1..];
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || after.as_bytes().get(digits) != Some(&b':') {
        return None;
    }
    Some((path, after))
}
