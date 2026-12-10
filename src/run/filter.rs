use super::*;

/// Core preservation-first dispatcher across the shipped command families.
#[cfg(test)]
#[must_use]
pub fn filter_output(family: CommandFamily, subcommand: Option<&str>, raw: &str) -> String {
    filter_output_inner(family, subcommand, raw, None)
}

#[must_use]
pub fn filter_output_for_exit(
    family: CommandFamily,
    subcommand: Option<&str>,
    raw: &str,
    exit_code: i32,
) -> String {
    filter_output_inner(family, subcommand, raw, Some(exit_code))
}

pub(super) fn filter_output_inner(
    family: CommandFamily,
    subcommand: Option<&str>,
    raw: &str,
    exit_code: Option<i32>,
) -> String {
    match family {
        CommandFamily::CargoTest => filter_cargo_test(raw),
        CommandFamily::CargoBuild => filter_cargo_build(raw),
        CommandFamily::TestRunner => filter_test_runner_with_exit(raw, exit_code),
        CommandFamily::Git => filter_git(subcommand, raw),
        CommandFamily::Search => filter_search(raw),
        CommandFamily::Linter => filter_linter(raw),
        CommandFamily::JsonArray => filter_json_array(raw).unwrap_or_else(|| filter_generic(raw)),
        CommandFamily::Listing => filter_listing(raw, subcommand == Some("time")),
        CommandFamily::Generic => filter_json_array(raw)
            .or_else(|| filter_tabular(raw))
            .or_else(|| filter_structured_config(raw))
            .unwrap_or_else(|| filter_generic(raw)),
    }
}

/// `ls -l` keeps each entry's name, size and kind (`dir/`, `tool*` for an executable, `link -> target`) and drops the
/// permission, link-count, owner and group columns, and the date unless the listing is sorted or shown by time
/// (`subcommand` is `"time"` then). `.` and `..` and the `total` line go; other lines (plain `ls`, `dir:` headers of
/// `ls -R`) pass through.
pub(super) fn filter_listing(raw: &str, keep_time: bool) -> String {
    let mut out = String::with_capacity(raw.len() / 2);
    for line in raw.lines() {
        if line.strip_prefix("total ").is_some_and(|n| {
            n.trim()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.')
        }) {
            continue;
        }
        match long_listing_entry(line, keep_time) {
            Some(None) => continue,
            Some(Some(entry)) => out.push_str(&entry),
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// One `ls -l` line made short: `None` when the line is not a long-format entry, `Some(None)` for `.` and `..`.
pub(super) fn long_listing_entry(line: &str, keep_time: bool) -> Option<Option<String>> {
    let mut tokens: Vec<(usize, &str)> = Vec::with_capacity(9);
    let mut rest = line;
    let mut offset = 0;
    while tokens.len() < 9 {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            break;
        }
        let start = offset + (rest.len() - trimmed.len());
        let len = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        tokens.push((start, &trimmed[..len]));
        offset = start + len;
        rest = &line[offset..];
    }
    let perms = tokens.first()?.1.as_bytes();
    let kinds = b"-dlcbps";
    if !(10..=11).contains(&perms.len())
        || !kinds.contains(&perms[0])
        || !perms[1..10].iter().all(|c| b"rwxsStT-".contains(c))
    {
        return None;
    }
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit());
    if tokens.len() < 8 || !digits(tokens[1].1) || !digits(tokens[4].1) {
        return None;
    }
    let size: u64 = tokens[4].1.parse().ok()?;
    // `2026-11-23 10:31[:00.000] [+0100]` (`--time-style`) or `Nov 23 10:31` / `Nov 23  2025`.
    let date_end = if tokens[5].1.len() == 10 && tokens[5].1.as_bytes()[4] == b'-' {
        let mut end = 6;
        if tokens.get(end).is_some_and(|t| t.1.contains(':')) {
            end += 1;
        }
        if tokens
            .get(end)
            .is_some_and(|t| t.1.len() == 5 && matches!(t.1.as_bytes()[0], b'+' | b'-'))
        {
            end += 1;
        }
        end
    } else if tokens[5].1.len() == 3
        && tokens[5].1.bytes().all(|c| c.is_ascii_alphabetic())
        && digits(tokens[6].1)
    {
        8
    } else {
        return None;
    };
    let name_at = tokens.get(date_end)?.0;
    let name = &line[name_at..];
    if name == "." || name == ".." || name == "./" || name == "../" {
        return Some(None);
    }
    let mut entry = String::new();
    if keep_time {
        entry.push_str(&line[tokens[5].0..tokens[date_end - 1].0 + tokens[date_end - 1].1.len()]);
        entry.push_str("  ");
    }
    entry.push_str(name);
    match perms[0] {
        b'd' if !name.ends_with('/') => entry.push('/'),
        b'd' | b'l' => {}
        _ => {
            if [perms[3], perms[6], perms[9]]
                .iter()
                .any(|c| matches!(c, b'x' | b's' | b't'))
            {
                entry.push('*');
            }
            entry.push_str("  ");
            entry.push_str(&human_size(size));
        }
    }
    Some(Some(entry))
}

pub(super) fn human_size(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let b = bytes as f64;
    match bytes {
        0..1024 => format!("{bytes}"),
        1024..1_048_576 => format!("{:.1}K", b / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1}M", b / 1_048_576.0),
        _ => format!("{:.1}G", b / 1_073_741_824.0),
    }
}

pub(super) fn strip_ansi(s: &str) -> String {
    strip_ansi_cow(s).into_owned()
}

/// `s` without ANSI escapes; borrowed (no copy) when it has none.
pub(super) fn strip_ansi_cow(s: &str) -> std::borrow::Cow<'_, str> {
    static ANSI_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(rx) = ANSI_RE
        .get_or_init(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").ok())
        .as_ref()
    else {
        return std::borrow::Cow::Borrowed(s);
    };
    rx.replace_all(s, "")
}

pub(super) fn is_cargo_progress_line(trimmed: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "Compiling ",
        "Checking ",
        "Downloading ",
        "Downloaded ",
        "Updating ",
        "Locking ",
        "Fresh ",
        "Documenting ",
        "Blocking waiting for file lock",
        "Packaging ",
        "Archiving ",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

pub(super) fn is_rustc_diag_start(trimmed: &str) -> bool {
    trimmed.starts_with("error[")
        || trimmed.starts_with("error:")
        || trimmed.starts_with("warning:")
        || trimmed.starts_with("warning[")
}

pub(super) fn is_rustc_diag_continuation(line: &str, trimmed: &str) -> bool {
    trimmed.starts_with("--> ")
        || trimmed.starts_with("|")
        || trimmed.starts_with("= ")
        || trimmed.starts_with("note:")
        || trimmed.starts_with("help:")
        || trimmed.starts_with("...")
        || line
            .bytes()
            .take_while(|b| b.is_ascii_whitespace() || b.is_ascii_digit())
            .count()
            > 0
            && line.contains(" | ")
        || line.trim_start().starts_with("| ")
}

/// Cargo's `Caused by:` chain holds the real error for manifest, build-script and crashed-test failures (#542). True for
/// a `Caused by:` line and for the indented lines under it, blank lines between chained blocks included; a blank line
/// leaves the block open, any other unindented line, or a cargo progress line, closes it.
pub(super) fn in_caused_by_chain(line: &str, trimmed: &str, open: &mut bool) -> bool {
    if trimmed.starts_with("Caused by:") {
        *open = true;
        return true;
    }
    if trimmed.is_empty() {
        return false;
    }
    let indented = line.starts_with(|c: char| c.is_ascii_whitespace());
    *open = *open
        && indented
        && !is_cargo_progress_line(trimmed)
        && !trimmed.starts_with("Running ")
        && !trimmed.starts_with("Doc-tests ");
    *open
}

/// Cargo output where Windows Application Control blocked the programs cargo built (#392): the first block, which names the
/// crate and the program, then one note instead of the same error once per build script still running at that moment.
pub(super) fn first_wac_block(clean: &str) -> Option<String> {
    let blocked = |line: &str| line.trim_end().as_bytes().ends_with(WAC_BLOCK);
    let blocks = clean.lines().filter(|l| blocked(l)).count();
    if blocks == 0 {
        return None;
    }
    let mut kept = Vec::new();
    let mut compiled = 0usize;
    for line in clean.lines() {
        let trimmed = line.trim();
        if is_cargo_progress_line(trimmed) {
            if trimmed.starts_with("Compiling ") || trimmed.starts_with("Checking ") {
                compiled += 1;
            }
            continue;
        }
        if !trimmed.is_empty() {
            kept.push(line.to_string());
        }
        if blocked(line) {
            break;
        }
    }
    if compiled > 0 {
        kept.insert(0, format!("cargo: {compiled} crates compiled/checked"));
    }
    let more = match blocks - 1 {
        0 => String::new(),
        n => format!(" {n} more blocked build script(s) left out."),
    };
    kept.push(format!(
        "note: Windows Application Control does not let programs built on this machine run (os error 4551).{more} \
         Build in Docker or WSL 2 instead (HOW-TO.md)."
    ));
    Some(kept.join("\n"))
}

pub(super) fn filter_cargo_build(raw: &str) -> String {
    let clean = strip_ansi(raw);
    if let Some(wac) = first_wac_block(&clean) {
        return wac;
    }
    let mut kept = Vec::new();
    let mut compiled = 0usize;
    let mut in_diag = false;
    let mut in_caused_by = false;

    for line in clean.lines() {
        let trimmed = line.trim();
        if in_caused_by_chain(line, trimmed, &mut in_caused_by) {
            kept.push(line.to_string());
            in_diag = false;
            continue;
        }
        if trimmed.is_empty() {
            if in_diag {
                kept.push(String::new());
                in_diag = false;
            }
            continue;
        }
        if is_cargo_progress_line(trimmed) {
            if trimmed.starts_with("Compiling ") || trimmed.starts_with("Checking ") {
                compiled += 1;
            }
            in_diag = false;
            continue;
        }
        if is_rustc_diag_start(trimmed) {
            in_diag = true;
            kept.push(line.to_string());
            continue;
        }
        if in_diag && is_rustc_diag_continuation(line, trimmed) {
            kept.push(line.to_string());
            continue;
        }
        in_diag = false;
        if trimmed.starts_with("Finished ")
            || trimmed.starts_with("error")
            || trimmed.contains("could not compile")
            || trimmed.contains("aborting due to")
            || trimmed.contains("generated ")
            || trimmed.starts_with("Caused by:")
            || trimmed.starts_with("note:")
        {
            kept.push(line.to_string());
        }
    }

    if kept.is_empty() && compiled > 0 {
        return format!("cargo: ok ({compiled} crates)");
    }
    if compiled > 0 && !kept.iter().any(|l| l.starts_with("Finished ")) {
        kept.insert(0, format!("cargo: {compiled} crates compiled/checked"));
    }
    kept.join("\n")
}

pub(super) fn filter_cargo_test(raw: &str) -> String {
    let clean = strip_ansi(raw);
    if let Some(wac) = first_wac_block(&clean) {
        return wac;
    }
    let mut kept = Vec::new();
    let mut in_diag = false;
    let mut in_failures = false;
    let mut in_caused_by = false;
    let mut suites_ok = 0usize;
    let mut total_passed = 0usize;
    let mut total_failed = 0usize;
    let mut total_ignored = 0usize;

    static RESULT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let result_re = RESULT_RE
        .get_or_init(|| {
            Regex::new(r"^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored;").ok()
        })
        .as_ref();

    for line in clean.lines() {
        let trimmed = line.trim();

        if in_caused_by_chain(line, trimmed, &mut in_caused_by) {
            kept.push(line.to_string());
            in_diag = false;
            continue;
        }

        if trimmed == "failures:" {
            in_failures = true;
            in_diag = false;
            kept.push(line.to_string());
            continue;
        }

        if let Some(re) = result_re
            && let Some(cap) = re.captures(trimmed)
        {
            in_failures = false;
            in_diag = false;
            let status = cap.get(1).map_or("", |m| m.as_str());
            let passed: usize = cap
                .get(2)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            let failed: usize = cap
                .get(3)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            let ignored: usize = cap
                .get(4)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            total_passed += passed;
            total_failed += failed;
            total_ignored += ignored;
            if status == "ok" && failed == 0 {
                suites_ok += 1;
            } else {
                kept.push(line.to_string());
            }
            continue;
        }

        if in_failures {
            kept.push(line.to_string());
            continue;
        }

        if trimmed.is_empty() {
            if in_diag {
                kept.push(String::new());
                in_diag = false;
            }
            continue;
        }

        if is_cargo_progress_line(trimmed)
            || trimmed.starts_with("Running ")
            || trimmed.starts_with("Doc-tests ")
            || trimmed.starts_with("running ")
            || (trimmed.starts_with("test ") && trimmed.ends_with(" ... ok"))
            || (trimmed.starts_with("test ") && trimmed.ends_with(" ... ignored"))
            || trimmed.starts_with("Finished ")
        {
            in_diag = false;
            continue;
        }

        if is_rustc_diag_start(trimmed) {
            in_diag = true;
            kept.push(line.to_string());
            continue;
        }

        if in_diag && is_rustc_diag_continuation(line, trimmed) {
            kept.push(line.to_string());
            continue;
        }
        in_diag = false;

        if (trimmed.starts_with("test ") && trimmed.contains("FAILED"))
            || trimmed.contains("panicked at")
            || trimmed.contains("assertion")
            || trimmed.starts_with("error")
            || trimmed.contains("could not compile")
            || trimmed.contains("test failed")
        {
            kept.push(line.to_string());
        }
    }

    if suites_ok > 0 || total_passed > 0 || total_failed > 0 {
        let summary = format!(
            "test summary: {} suites ok, {} passed, {} failed, {} ignored",
            suites_ok, total_passed, total_failed, total_ignored
        );
        kept.push(summary);
    }

    if kept.is_empty() {
        raw.to_string()
    } else {
        let joined = kept.join("\n");
        const TEST_RUNNER_MAX_BYTES: usize = 2_400;
        if joined.len() <= TEST_RUNNER_MAX_BYTES {
            joined
        } else {
            let head_budget = (TEST_RUNNER_MAX_BYTES * 28) / 100;
            let tail_budget = TEST_RUNNER_MAX_BYTES.saturating_sub(head_budget + 40);
            let head_end = joined.floor_char_boundary(head_budget);
            let tail_start = joined.ceil_char_boundary(joined.len().saturating_sub(tail_budget));
            format!(
                "{}\n[... middle truncated ...]\n{}",
                &joined[..head_end],
                &joined[tail_start..]
            )
        }
    }
}

/// A line where the runner itself states a total or the verdict: unittest `Ran 24 tests in 0.5s` and `OK`, pytest
/// `120 passed in 3.4s`. These are kept verbatim so a summary never has to count anything (#328).
pub(super) fn is_runner_total(trimmed: &str) -> bool {
    let counted = |word: &str| {
        trimmed
            .split_whitespace()
            .next()
            .is_some_and(|w| w.chars().all(|c| c.is_ascii_digit()) && !w.is_empty())
            && trimmed.contains(word)
    };
    (trimmed.starts_with("Ran ") && trimmed.contains(" test"))
        || trimmed == "OK"
        || trimmed.starts_with("OK (")
        || counted(" passed")
        || counted(" failed")
}

/// `file.go:5:2: undefined: foo`, `src/a.ts:3:1: error`, `C:\x\a.go:9: msg`: a compiler diagnostic at the start of a
/// line. Indented lines are not (`    a_test.go:12: t.Log text` is a test's own log).
pub(super) fn is_path_diagnostic(line: &str) -> bool {
    if line.starts_with(char::is_whitespace) {
        return false;
    }
    let b = line.as_bytes();
    let rest = if b.len() > 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'\\' | b'/')
    {
        &line[2..]
    } else {
        line
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let Some((path, tail)) = rest.split_once(':') else {
        return false;
    };
    if path.is_empty() || path.contains(char::is_whitespace) || !path.contains('.') {
        return false;
    }
    let Some((row, after)) = tail.split_once(':') else {
        return false;
    };
    digits(row)
        && match after.split_once(':') {
            Some((col, msg)) if digits(col) => msg.starts_with(' '),
            _ => after.starts_with(' '),
        }
}

/// Go prints `# pkg` or `# pkg [pkg.test]` above the compiler errors of a package that does not build.
pub(super) fn is_go_package_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("# ") else {
        return false;
    };
    let mut words = rest.split_whitespace();
    words.next().is_some_and(|p| !p.is_empty())
        && words.next().is_none_or(|w| w.starts_with('['))
        && words.next().is_none()
}

pub(super) fn normalize_terminal_output(raw: &str) -> String {
    let norm = if raw.contains("\r\n") {
        std::borrow::Cow::Owned(raw.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let mut out = String::with_capacity(norm.len());
    let mut first = true;
    let mut push = |frame: &str| {
        if !first {
            out.push('\n');
        }
        first = false;
        out.push_str(frame);
    };
    for line in norm.split('\n') {
        let after_2k = line.rsplit("\x1b[2K").next().unwrap_or(line);
        if after_2k.contains('\r') {
            let last_non_empty = after_2k
                .split('\r')
                .map(strip_ansi_cow)
                .rfind(|s| !s.trim().is_empty());
            match last_non_empty {
                Some(s) => push(&s),
                None => continue,
            }
        } else {
            let stripped = strip_ansi_cow(after_2k);
            if line.contains("\x1b[2K") && stripped.trim().is_empty() {
                continue;
            }
            push(&stripped);
        }
    }
    out
}

pub(super) fn strip_benign_zero_counts(line: &str) -> String {
    let mut s = line.to_ascii_lowercase();
    for pat in [
        "0 errors",
        "0 error",
        "0 warnings",
        "0 warning",
        "0 failures",
        "0 failure",
        "no errors",
        "no warnings",
        "errors: 0",
        "errors=0",
        "failures: 0",
        "failures=0",
        "warnings: 0",
        "warnings=0",
    ] {
        let mut search_from = 0usize;
        while let Some(rel) = s[search_from..].find(pat) {
            let pos = search_from + rel;
            let prefix = &s[..pos];
            let next = s.as_bytes().get(pos + pat.len()).copied();
            let left_ok = prefix
                .as_bytes()
                .last()
                .is_none_or(|b| !b.is_ascii_alphanumeric())
                && !prefix.ends_with("worker #")
                && !prefix.ends_with("task-");
            let right_ok = if pat.ends_with('0') {
                next.is_none_or(|b| !b.is_ascii_digit())
            } else {
                next.is_none_or(|b| !b.is_ascii_alphanumeric())
            };
            if left_ok && right_ok {
                s.replace_range(pos..pos + pat.len(), " ");
                search_from = pos + 1;
            } else {
                search_from = pos + pat.len();
            }
        }
    }
    s
}

pub(super) fn is_benign_zero_noise(trimmed: &str) -> bool {
    if is_runner_total(trimmed) {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    let stripped = strip_benign_zero_counts(&low);
    stripped != low
        && !["fail", "error", "assert", "panic", "exception", "traceback"]
            .iter()
            .any(|kw| stripped.contains(kw))
}

pub(super) fn is_json_info_log(trimmed: &str) -> bool {
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    let is_info_level = low.contains("\"level\":10")
        || low.contains("\"level\":20")
        || low.contains("\"level\":30")
        || low.contains("\"level\": 10")
        || low.contains("\"level\": 20")
        || low.contains("\"level\": 30")
        || low.contains("\"level\":\"trace\"")
        || low.contains("\"level\":\"debug\"")
        || low.contains("\"level\":\"info\"")
        || low.contains("\"level\": \"trace\"")
        || low.contains("\"level\": \"debug\"")
        || low.contains("\"level\": \"info\"");
    if !is_info_level {
        return false;
    }
    let cleaned = strip_benign_zero_counts(&low);
    let has_real_error = cleaned.contains("\"statuscode\":5")
        || cleaned.contains("\"statuscode\": 5")
        || cleaned.contains("status=5")
        || cleaned.contains("http/1.1 5")
        || cleaned.contains("http/2 5")
        || cleaned.contains("error")
        || cleaned.contains("exception")
        || cleaned.contains("failed")
        || cleaned.contains("fatal")
        || cleaned.contains("panic");
    !has_real_error
}

#[cfg(test)]
pub(super) fn filter_test_runner(raw: &str) -> String {
    filter_test_runner_with_exit(raw, None)
}

/// Compact suite/module breakdown for passing test lines omitted from a partial failure run.
pub(super) fn extract_passing_suite(trimmed: &str) -> Option<String> {
    if let Some(before_ok) = trimmed.strip_suffix(" ... ok") {
        if let Some(without_paren) = before_ok.strip_suffix(')')
            && let Some(open) = without_paren.rfind('(')
        {
            let inner = without_paren[open + 1..].trim();
            let mut parts = inner.split('.').filter(|s| !s.is_empty());
            if let Some(first) = parts.next() {
                if first == "tests"
                    && let Some(second) = parts.next()
                    && second.starts_with(|c: char| !c.is_uppercase())
                {
                    return Some(format!("tests.{second}"));
                }
                return Some(first.to_string());
            }
        }
        if let Some(rest) = before_ok.strip_prefix("test ") {
            let clean = rest.trim();
            if let Some((module, _)) = clean.rsplit_once("::") {
                return Some(module.to_string());
            }
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    if let Some((head, tail)) = trimmed.split_once(" PASSED")
        && (tail.is_empty() || tail.starts_with([' ', '\t', '[']))
    {
        let suite = head
            .split_once("::")
            .map_or(head, |(file_part, _)| file_part)
            .trim();
        if !suite.is_empty() {
            return Some(suite.to_string());
        }
    }
    if let Some(rest) = trimmed.strip_prefix("PASS ")
        && let Some(suite) = rest.split_whitespace().next().filter(|s| !s.is_empty())
    {
        return Some(suite.to_string());
    }
    None
}

pub(super) fn format_passing_summary(total: usize, groups: &BTreeMap<String, usize>) -> String {
    const MAX_GROUPS: usize = 8;
    const MAX_LINE_BYTES: usize = 180;
    let prefix = format!("passed ({total}): ");
    let mut rendered = Vec::new();
    let mut len = prefix.len();
    let total_groups = groups.len();
    for (idx, (suite, count)) in groups.iter().enumerate() {
        if idx >= MAX_GROUPS {
            break;
        }
        let item = format!("{suite} ({count})");
        let rem_after = total_groups.saturating_sub(idx + 1);
        let tail_reserve = if rem_after > 0 {
            format!(", +{rem_after} more").len()
        } else {
            0
        };
        let sep = if rendered.is_empty() { 0 } else { 2 };
        if len + sep + item.len() + tail_reserve <= MAX_LINE_BYTES || rendered.is_empty() {
            len += sep + item.len();
            rendered.push(item);
        } else {
            break;
        }
    }
    let rem = total_groups.saturating_sub(rendered.len());
    let mut out = format!("{prefix}{}", rendered.join(", "));
    if rem > 0 {
        out.push_str(&format!(", +{rem} more"));
    }
    out
}

/// `_____ test_name _____`: pytest's failure header, underscores widening with the name's length.
pub(super) fn is_pytest_header(trimmed: &str) -> bool {
    trimmed.starts_with("___")
        && trimmed.ends_with("___")
        && trimmed.trim_start_matches('_').starts_with(' ')
        && trimmed.trim_end_matches('_').ends_with(' ')
        && !trimmed.trim_matches('_').trim().is_empty()
}

/// A line of only `=` or only `-`, 20 or more long: the banners unittest puts around each failure (#610).
pub(super) fn is_unittest_banner(trimmed: &str) -> bool {
    trimmed.len() >= 20
        && (trimmed.bytes().all(|b| b == b'=') || trimmed.bytes().all(|b| b == b'-'))
}

/// `File "tests/a.py", line 21, in test_x` -> (`tests/a.py`, 21, `test_x`).
pub(super) fn parse_python_frame(trimmed: &str) -> Option<(&str, &str, &str)> {
    let rest = trimmed.strip_prefix("File \"")?;
    let (path, rest) = rest.split_once("\", line ")?;
    let (num, func) = rest.split_once(", in ").unwrap_or((rest, ""));
    num.bytes()
        .all(|b| b.is_ascii_digit())
        .then_some((path, num, func))
}

pub(super) fn is_python_library_frame(path: &str) -> bool {
    path.starts_with('<')
        || path.contains("site-packages")
        || path.contains("dist-packages")
        || path.contains("/lib/python")
        || path.contains(r"\lib\python")
}

/// One unittest `FAIL:`/`ERROR:` block (header first, banners excluded) as the test id, the failing `file:line` and the
/// exception text. `None` keeps the block verbatim: chained exceptions, no traceback, no exception line.
pub(super) fn compact_unittest_block(block: &[&str]) -> Option<Vec<String>> {
    let tracebacks = block
        .iter()
        .filter(|l| l.trim() == "Traceback (most recent call last):")
        .count();
    if tracebacks != 1
        || block.iter().any(|l| {
            l.starts_with("The above exception was") || l.starts_with("During handling of")
        })
    {
        return None;
    }
    let start = block
        .iter()
        .position(|l| l.trim() == "Traceback (most recent call last):")?;
    let mut frames = Vec::new();
    let mut idx = start + 1;
    while idx < block.len() {
        let line = block[idx];
        if line.trim().is_empty() {
            idx += 1;
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            break;
        }
        if let Some(frame) = parse_python_frame(line.trim()) {
            frames.push(frame);
        }
        idx += 1;
    }
    const MAX_EXCEPTION_LINES: usize = 8;
    let exception: Vec<&str> = block[idx.min(block.len())..]
        .iter()
        .take_while(|l| !l.trim().is_empty())
        .take(MAX_EXCEPTION_LINES)
        .copied()
        .collect();
    if exception.is_empty() || frames.is_empty() {
        return None;
    }
    let deepest = *frames.last()?;
    let project = frames
        .iter()
        .rev()
        .find(|f| !is_python_library_frame(f.0))
        .copied()
        .unwrap_or(deepest);
    let show = |(path, num, func): (&str, &str, &str)| {
        if func.is_empty() {
            format!("  {path}:{num}")
        } else {
            format!("  {path}:{num} in {func}")
        }
    };
    let mut out = vec![block[0].trim_end().to_string(), show(project)];
    if deepest != project {
        out.push(show(deepest));
    }
    out.extend(exception.iter().map(|l| l.trim_end().to_string()));
    Some(out)
}

/// One pytest `___ test ___` block (header first) as the test id, the failing `file:line: Exception` location and the
/// `E   ` lines. Source excerpts, intermediate frames and captured output are left to `footnote output`.
pub(super) fn compact_pytest_block(block: &[&str]) -> Option<Vec<String>> {
    const MAX_E_LINES: usize = 8;
    let is_location = |l: &str| {
        // `tests/test_a.py:12: AssertionError`; intermediate frames read `src/a.py:5: in func`.
        l.split_once(':').is_some_and(|(path, rest)| {
            !path.contains(char::is_whitespace)
                && path.contains('.')
                && rest.split_once(':').is_some_and(|(n, tail)| {
                    !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                        && !tail.trim().is_empty()
                })
        })
    };
    let location = block[1..]
        .iter()
        .rev()
        .map(|l| l.trim_end())
        .find(|l| !l.starts_with(char::is_whitespace) && is_location(l))?;
    let e_lines: Vec<&str> = block[1..]
        .iter()
        .map(|l| l.trim_end())
        .filter(|l| l.starts_with("E  "))
        .take(MAX_E_LINES)
        .collect();
    if e_lines.is_empty() {
        return None;
    }
    let mut out = vec![block[0].trim_end().to_string(), location.to_string()];
    out.extend(e_lines.iter().map(|l| (*l).to_string()));
    Some(out)
}

/// Shrink Python `unittest` and `pytest` failure blocks to test id, failing location and exception (#610). Text that
/// holds neither shape, and any block that cannot be read safely, comes back unchanged; the full text stays behind
/// `footnote output <handle>`.
pub(super) fn compact_python_failures(clean: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = clean.lines().collect();
    let pytest = lines
        .iter()
        .any(|l| l.starts_with("===") && l.contains("FAILURES"));
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut changed = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        let unittest_header = (trimmed.starts_with("FAIL: ") || trimmed.starts_with("ERROR: "))
            && !line.starts_with(char::is_whitespace);
        let pytest_header =
            pytest && is_pytest_header(trimmed) && !line.starts_with(char::is_whitespace);
        if !unittest_header && !pytest_header {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < lines.len() {
            let t = lines[end].trim();
            let stop = if unittest_header {
                (is_unittest_banner(t) && end > i + 1)
                    || ((t.starts_with("FAIL: ") || t.starts_with("ERROR: "))
                        && !lines[end].starts_with(char::is_whitespace))
            } else {
                t.starts_with("===") || is_pytest_header(t)
            };
            if stop {
                break;
            }
            end += 1;
        }
        let block = &lines[i..end];
        let compact = if unittest_header {
            compact_unittest_block(block)
        } else {
            compact_pytest_block(block)
        };
        let shrunk = compact.filter(|c| {
            c.iter().map(|l| l.len() + 1).sum::<usize>()
                < block.iter().map(|l| l.len() + 1).sum::<usize>()
        });
        let compacted = shrunk.is_some();
        match shrunk {
            Some(c) => {
                if unittest_header && out.last().is_some_and(|l| is_unittest_banner(l.trim())) {
                    out.pop();
                }
                out.extend(c);
            }
            None => out.extend(block.iter().map(|l| (*l).to_string())),
        }
        changed |= compacted;
        // A unittest banner that closed the block carries nothing the next header or `Ran N tests` does not.
        i = end;
        if unittest_header && compacted && i < lines.len() && is_unittest_banner(lines[i].trim()) {
            i += 1;
        }
    }
    if changed {
        Cow::Owned(out.join("\n"))
    } else {
        Cow::Borrowed(clean)
    }
}

pub(super) fn filter_test_runner_with_exit(raw: &str, exit_code: Option<i32>) -> String {
    if raw.len() <= TEST_RUNNER_PASSTHROUGH_BYTES {
        return raw.to_string();
    }
    let normalized = normalize_terminal_output(raw);
    let clean = compact_python_failures(&normalized);
    let mut kept = Vec::new();
    let mut saw_passing = false;
    let mut passing_total = 0usize;
    let mut passing_groups: BTreeMap<String, usize> = BTreeMap::new();
    let mut in_failure_block = false;
    let mut dropped_noise = 0usize;
    let mut non_noise_tail: Vec<String> = Vec::new();
    let mut non_noise_all: Vec<&str> = Vec::new();
    let push_tail = |tail: &mut Vec<String>, line: &str| {
        if tail.len() == 5 {
            tail.remove(0);
        }
        tail.push(line.to_string());
    };

    for line in clean.lines() {
        let trimmed = line.trim();

        // Detect passing individual test lines across pytest, node --test, jest/vitest, go test, unittest.
        if !in_failure_block
            && (trimmed.starts_with("✔ ")
                || trimmed.starts_with("✓ ")
                || trimmed.starts_with("PASS ")
                || trimmed.starts_with("--- PASS:")
                || trimmed.starts_with("=== RUN ")
                || trimmed.starts_with("ok  \t")
                || trimmed.ends_with(" PASSED")
                || trimmed.contains(" PASSED [")
                || ((trimmed.starts_with("test_") || trimmed.starts_with("test "))
                    && trimmed.ends_with(" ... ok"))
                || (trimmed.chars().all(|c| c == '.' || c == 's' || c == ' ')
                    && trimmed.contains('.')))
        {
            saw_passing = true;
            if let Some(suite) = extract_passing_suite(trimmed) {
                passing_total += 1;
                *passing_groups.entry(suite).or_insert(0) += 1;
            }
            continue;
        }

        if is_json_info_log(trimmed) || is_benign_zero_noise(trimmed) {
            dropped_noise += 1;
            continue;
        }

        // Skip pytest/node boilerplate lines outside failure blocks.
        if !in_failure_block
            && (trimmed.starts_with("platform ")
                || trimmed.starts_with("cachedir:")
                || trimmed.starts_with("rootdir:")
                || trimmed.starts_with("configfile:")
                || trimmed.starts_with("plugins:")
                || trimmed.starts_with("collecting ...")
                || trimmed.starts_with("collected ")
                || trimmed.starts_with("ℹ suites 0")
                || trimmed.starts_with("ℹ cancelled 0")
                || trimmed.starts_with("ℹ skipped 0")
                || trimmed.starts_with("ℹ todo 0")
                || trimmed.starts_with("ℹ duration_ms "))
        {
            continue;
        }

        if !trimmed.is_empty() {
            push_tail(&mut non_noise_tail, line);
            non_noise_all.push(line);
        }

        if !in_failure_block && trimmed.starts_with("PASS:") {
            saw_passing = true;
            if kept.len() < 12 {
                kept.push(line.to_string());
            }
            continue;
        }

        // Unittest verdict/count lines close any failure block rather than opening one on `FAILED (...)`.
        if trimmed.starts_with("FAILED (")
            || (trimmed.starts_with("Ran ") && trimmed.contains(" tests in "))
        {
            in_failure_block = false;
            kept.push(line.to_string());
            continue;
        }

        if trimmed.starts_with("===") && trimmed.contains("FAILURES")
            || trimmed.starts_with("___ ")
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAIL:")
            || trimmed.starts_with("ERROR:")
            || trimmed.starts_with("FAILED ")
            || trimmed.starts_with("--- FAIL:")
            || trimmed.starts_with("✖ ")
            || trimmed.starts_with("Traceback (most recent call last):")
        {
            in_failure_block = true;
            kept.push(line.to_string());
            continue;
        }

        if in_failure_block {
            if trimmed.starts_with("===")
                && (trimmed.contains("short test summary") || trimmed.contains(" passed"))
            {
                in_failure_block = false;
            }
            kept.push(line.to_string());
            continue;
        }

        // An error header (`TypeError: …`, `Error [ERR_MODULE_NOT_FOUND]: …`) is often the only cause node prints (#679).
        if is_runner_total(trimmed) {
            kept.push(line.to_string());
            continue;
        }

        let error_header = trimmed.split_once([':', ' ']).is_some_and(|(head, _)| {
            head.ends_with("Error") && head.chars().all(char::is_alphanumeric)
        });
        if error_header
            || trimmed.starts_with("E   ")
            || trimmed.contains("FAILED")
            || trimmed.contains("ERROR")
            || trimmed.contains("AssertionError")
            || trimmed.contains("Assert")
            || trimmed.starts_with("ℹ tests ")
            || trimmed.starts_with("ℹ pass ")
            || trimmed.starts_with("ℹ fail ")
            || (trimmed.starts_with("===") && trimmed.ends_with("==="))
            || trimmed.starts_with("Tests:")
            || trimmed.starts_with("Test Suites:")
            || trimmed.starts_with("FAIL\t")
            // The only explanation of a Go build failure or a test timeout (#543).
            || trimmed.starts_with("panic:")
            || is_go_package_header(line)
            || is_path_diagnostic(line)
        {
            kept.push(line.to_string());
        }
    }

    const TEST_RUNNER_MAX_BYTES: usize = 2_400;
    let cap_output = |joined: String| -> String {
        if joined.len() <= TEST_RUNNER_MAX_BYTES {
            joined
        } else {
            let head_budget = (TEST_RUNNER_MAX_BYTES * 28) / 100;
            let tail_budget = TEST_RUNNER_MAX_BYTES.saturating_sub(head_budget + 40);
            let head_end = joined.floor_char_boundary(head_budget);
            let tail_start = joined.ceil_char_boundary(joined.len().saturating_sub(tail_budget));
            format!(
                "{}\n[... middle truncated ...]\n{}",
                &joined[..head_end],
                &joined[tail_start..]
            )
        }
    };

    let failed = exit_code.is_some_and(|code| code != 0);
    if kept.is_empty() && failed {
        return if non_noise_all.is_empty() {
            cap_output(clean.into_owned())
        } else {
            cap_output(non_noise_all.join("\n"))
        };
    }

    // Passing lines are counted by no runner here, so the summary states no number the raw output did not print (#328).
    if kept.is_empty() && saw_passing {
        return "tests: ok".to_string();
    }
    if kept.is_empty() && dropped_noise > 0 {
        return if non_noise_tail.is_empty() {
            "tests: ok".to_string()
        } else {
            cap_output(non_noise_tail.join("\n"))
        };
    }
    if saw_passing
        && !kept.iter().any(|l| {
            l.contains("passed") || l.contains("pass ") || l.trim_start().starts_with("PASS:")
        })
    {
        if !passing_groups.is_empty() {
            kept.push(format_passing_summary(passing_total, &passing_groups));
        } else {
            kept.push("(passing test lines omitted)".to_string());
        }
    }
    if kept.is_empty() {
        raw.to_string()
    } else {
        cap_output(kept.join("\n"))
    }
}

pub(super) fn filter_git(subcommand: Option<&str>, raw: &str) -> String {
    if subcommand == Some("status-machine") {
        return raw.to_string();
    }
    let collapsed = collapse_line_ending_warnings(raw);
    let raw = collapsed.as_str();
    match subcommand {
        Some("push" | "pull" | "fetch" | "clone") => filter_git_transfer(raw),
        Some("status") => filter_git_status(raw),
        Some("log") => filter_git_log(raw),
        Some("diff" | "show") => filter_git_diff(raw),
        None if (raw.starts_with("diff --git ") || raw.starts_with("commit "))
            && raw
                .lines()
                .skip_while(|line| !line.starts_with("diff --git "))
                .any(|line| line.starts_with("@@ ")) =>
        {
            filter_git_diff(raw)
        }
        _ => filter_generic(raw),
    }
}

/// Git prints one `warning: in the working copy of 'x', LF will be replaced by CRLF …` line per file on Windows; two or
/// more become one line naming the first files.
pub(super) fn collapse_line_ending_warnings(raw: &str) -> String {
    let file_of = |line: &str| {
        let rest = line.strip_prefix("warning: in the working copy of '")?;
        let (file, tail) = rest.split_once("', ")?;
        (tail.contains("will be replaced by") && tail.ends_with("the next time Git touches it"))
            .then_some(file.to_string())
    };
    let files: Vec<String> = raw.lines().filter_map(file_of).collect();
    if files.len() < 2 {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut said = false;
    for line in raw.lines() {
        if file_of(line).is_some() {
            if !said {
                let shown: Vec<&str> = files.iter().take(5).map(String::as_str).collect();
                let more = files.len().saturating_sub(5);
                out.push_str(&format!(
                    "warning: Git will change line endings in {} files the next time it touches them: {}{}",
                    files.len(),
                    shown.join(", "),
                    if more > 0 { format!(" and {more} more") } else { String::new() }
                ));
                out.push('\n');
                said = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `git push/pull/fetch/clone` keep their ref updates, summaries and errors; object-counting progress, `remote:`
/// banners (such as the link to open a pull request) and `hint:` advice go.
pub(super) fn filter_git_transfer(raw: &str) -> String {
    const PROGRESS: &[&str] = &[
        "Enumerating objects",
        "Counting objects",
        "Compressing objects",
        "Writing objects",
        "Receiving objects",
        "Resolving deltas",
        "Unpacking objects",
        "Delta compression",
        "Total ",
    ];
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let line = line.rsplit('\r').next().unwrap_or(line);
        let low = line.to_ascii_lowercase();
        let alarming = ["error", "fatal", "rejected", "denied", "failed", "warning"]
            .iter()
            .any(|w| low.contains(w));
        if let Some(rest) = line.strip_prefix("remote: ")
            && (!alarming || PROGRESS.iter().any(|p| rest.starts_with(p)))
        {
            continue;
        }
        if line == "remote:" || line.starts_with("hint: ") || line == "hint:" {
            continue;
        }
        if PROGRESS.iter().any(|p| line.starts_with(p)) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub(super) fn filter_git_status(raw: &str) -> String {
    let mut out = Vec::new();
    let mut section = "";
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("(use \"git ") {
            continue;
        }
        if trimmed.starts_with("On branch ")
            || trimmed.starts_with("HEAD detached")
            || trimmed.starts_with("Your branch ")
            || trimmed.starts_with("nothing to commit")
            || trimmed.starts_with("You have unmerged paths")
        {
            out.push(trimmed.to_string());
            continue;
        }
        if trimmed == "Changes to be committed:" {
            section = "staged";
            continue;
        }
        if trimmed == "Changes not staged for commit:" {
            section = "unstaged";
            continue;
        }
        if trimmed == "Untracked files:" {
            section = "untracked";
            continue;
        }
        if trimmed == "Unmerged paths:" {
            section = "conflict";
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("modified:") {
            let code = if section == "staged" { "M " } else { " M" };
            out.push(format!("{code} {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("new file:") {
            out.push(format!("A  {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("deleted:") {
            let code = if section == "staged" { "D " } else { " D" };
            out.push(format!("{code} {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("renamed:") {
            out.push(format!("R  {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("both modified:") {
            out.push(format!("UU {}", rest.trim()));
        } else if trimmed.starts_with("no changes added")
            || trimmed.starts_with("nothing added to commit")
        {
            // git's closing hint: dropped, and never read as an untracked file.
        } else if section == "untracked" && line.starts_with(char::is_whitespace) {
            out.push(format!("?? {trimmed}"));
        } else {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

pub(super) fn filter_git_log(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    if !lines.iter().any(|l| l.starts_with("commit ")) {
        return filter_generic(raw);
    }
    let mut out = Vec::new();
    let mut sha = String::new();
    let mut author = String::new();
    let mut date = String::new();
    let mut subject = String::new();
    let flush = |out: &mut Vec<String>,
                 sha: &mut String,
                 author: &mut String,
                 date: &mut String,
                 subject: &mut String| {
        if !sha.is_empty() {
            let short = &sha[..sha.floor_char_boundary(8)];
            let a = author.split('<').next().unwrap_or(author).trim();
            out.push(format!("{short} {date} [{a}] {subject}"));
            sha.clear();
            author.clear();
            date.clear();
            subject.clear();
        }
    };
    for line in lines {
        if let Some(rest) = line.strip_prefix("commit ") {
            flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
            sha = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if let Some(rest) = line.strip_prefix("Author:") {
            author = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("Date:") {
            // Keep compact date (drop timezone noise when standard git date).
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            date = if tokens.len() >= 5 {
                format!("{} {} {}", tokens[1], tokens[2], tokens[4])
            } else {
                rest.trim().to_string()
            };
        } else if line.starts_with("Merge:") {
            continue;
        } else if subject.is_empty() && !line.trim().is_empty() {
            subject = line.trim().to_string();
        } else if line.contains("files changed") || line.contains("file changed") {
            flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
            out.push(format!("  {}", line.trim()));
        }
    }
    flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

pub(super) fn filter_git_diff(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let mut out = Vec::new();
    let mut in_patch = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("diff --") || line.starts_with("@@ ") {
            in_patch = true;
        }
        if line.starts_with("index ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
        {
            i += 1;
            continue;
        }
        // Keep headers, hunk markers, additions/deletions, conflict markers verbatim.
        let is_header = line.starts_with("diff --git ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("@@ ")
            || line.starts_with("Binary files ")
            || line.starts_with("new file mode ")
            || line.starts_with("deleted file mode ")
            || line.starts_with("rename from ")
            || line.starts_with("rename to ");
        let is_change = (line.starts_with('+') && !line.starts_with("+++ "))
            || (line.starts_with('-') && !line.starts_with("--- "))
            || line.starts_with("<<<<<<<")
            || line.starts_with("=======")
            || line.starts_with(">>>>>>>");

        if is_header || is_change {
            out.push(line);
        } else if in_patch && line.starts_with(' ') {
            // Preserve 1 line of adjacent unchanged context around any edit as byte-exact anchor.
            let prev_change = i > 0 && is_diff_edit_line(lines[i - 1]);
            let next_change = i + 1 < lines.len() && is_diff_edit_line(lines[i + 1]);
            if prev_change || next_change {
                out.push(line);
            }
        } else if !line.is_empty() {
            out.push(line);
        }
        i += 1;
    }
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

pub(super) fn is_diff_edit_line(line: &str) -> bool {
    (line.starts_with('+') && !line.starts_with("+++ "))
        || (line.starts_with('-') && !line.starts_with("--- "))
}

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

pub(super) fn filter_linter(raw: &str) -> String {
    static TSC_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let tsc_re = TSC_RE
        .get_or_init(|| Regex::new(r"^([^\s(]+)\((\d+),(\d+)\):\s*(.+)$").ok())
        .as_ref();

    let clean = strip_ansi(raw);
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut summaries: Vec<String> = Vec::new();

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("help:")
            || trimmed.starts_with("[*]")
            || trimmed.starts_with("= help:")
        {
            continue;
        }
        if let Some(re) = tsc_re
            && let Some(cap) = re.captures(trimmed)
        {
            let path = cap.get(1).map_or("", |m| m.as_str());
            let ln = cap.get(2).map_or("", |m| m.as_str());
            let col = cap.get(3).map_or("", |m| m.as_str());
            let msg = cap.get(4).map_or("", |m| m.as_str());
            if !groups.contains_key(path) {
                order.push(path.to_string());
            }
            groups
                .entry(path.to_string())
                .or_default()
                .push(format!("{ln}:{col} {msg}"));
            continue;
        }
        if let Some((path, rest)) = split_path_line(trimmed) {
            if !groups.contains_key(path) {
                order.push(path.to_string());
            }
            groups
                .entry(path.to_string())
                .or_default()
                .push(rest.to_string());
            continue;
        }
        if trimmed.contains("Found ")
            || trimmed.contains("error")
            || trimmed.contains("warning")
            || trimmed.contains("problem")
        {
            summaries.push(trimmed.to_string());
        }
    }

    if groups.is_empty() {
        return filter_generic(raw);
    }

    let mut out = Vec::new();
    for path in &order {
        if let Some(diags) = groups.get(path) {
            out.push(format!("{path}:"));
            for d in diags {
                out.push(format!("  {d}"));
            }
        }
    }
    for s in summaries {
        out.push(s);
    }
    out.join("\n")
}

pub(super) fn filter_generic(raw: &str) -> String {
    if raw.len() <= 256 {
        return raw.to_string();
    }
    let clean = normalize_terminal_output(raw);
    let mut filtered_lines: Vec<&str> = Vec::new();
    let mut info_omitted = 0usize;
    for l in clean.lines() {
        if is_json_info_log(l.trim()) {
            info_omitted += 1;
        } else {
            filtered_lines.push(l);
        }
    }
    if info_omitted < 4 && raw.len() <= GENERIC_THRESHOLD_BYTES {
        return raw.to_string();
    }
    if info_omitted >= 4 {
        let mut body = filtered_lines.join("\n");
        body.push_str(&format!(
            "\n[... {info_omitted} info log lines omitted ...]"
        ));
        if filtered_lines.len() <= 60 && body.len() <= GENERIC_THRESHOLD_BYTES {
            return body;
        }
    }
    let lines = if info_omitted >= 4 {
        filtered_lines
    } else {
        clean.lines().collect()
    };
    if lines.len() <= 60 {
        return lines.join("\n");
    }
    let head = 20usize;
    let tail = 20usize;
    let mut out: Vec<String> = Vec::new();
    for l in &lines[..head] {
        out.push((*l).to_string());
    }
    let mut middle_markers = Vec::new();
    for (idx, l) in lines[head..lines.len() - tail].iter().enumerate() {
        if is_important_line(l) && middle_markers.len() < 120 {
            middle_markers.push(format!("L{}: {l}", head + idx + 1));
        }
    }
    let omitted = lines
        .len()
        .saturating_sub(head + tail + middle_markers.len());
    out.push(format!(
        "[... {omitted} lines omitted, {} marker lines kept ...]",
        middle_markers.len()
    ));
    out.extend(middle_markers);
    out.push("[... tail ...]".to_string());
    for l in &lines[lines.len() - tail..] {
        out.push((*l).to_string());
    }
    out.join("\n")
}

#[must_use]
pub(super) fn is_important_line(line: &str) -> bool {
    let low = strip_benign_zero_counts(line);
    low.contains("error")
        || low.contains("failed")
        || low.contains("panic")
        || low.contains("exception")
        || low.contains("traceback")
        || low.contains("assertion")
        || low.contains("assert")
        || low.contains("warning:")
        || low.contains(" err!")
        || low.starts_with("err!")
        || low.contains("eresolve")
        || low.contains("fatal")
        || low.contains("critical")
        || low.contains("timeout")
        || low.contains("timed out")
        || low.contains("crashloopbackoff")
        || low.contains("oomkilled")
        || low.contains("imagepullbackoff")
        || low.contains("errimagepull")
        || low.contains("createcontainerconfigerror")
        || low.contains("evicted")
        || low.contains("permission denied")
        || low.contains("access denied")
        || low.contains("connection refused")
        || low.contains("econnrefused")
        || low.contains("eacces")
        || low.contains("status=500")
        || low.contains("status=502")
        || low.contains("status=503")
        || low.contains("status=504")
        || low.contains("http/1.1 5")
        || low.contains("http/2 5")
        || low
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == "fail")
        || line.contains("--> ")
        || line.starts_with("<<<<<<<")
}

#[cfg(feature = "code")]
pub(super) fn has_error_markers(text: &str) -> bool {
    text.lines().any(is_important_line)
}

/// Link failing tests or compiler errors to their symbols in the project's Footnote Code graph (read-only).
#[cfg(feature = "code")]
pub(super) fn resolve_code_links(cwd: &Path, digest: &str) -> String {
    let Ok(db) = crate::app::code_db(cwd) else {
        return String::new();
    };
    if !db.is_file() {
        return String::new();
    }
    let Ok(conn) =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return String::new();
    };

    static FILE_LINE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = FILE_LINE_RE
        .get_or_init(|| {
            Regex::new(r"([A-Za-z0-9_./\\-]+\.(?:rs|py|ts|tsx|js|jsx|go|java)):(\d+)").ok()
        })
        .as_ref();
    let Some(re) = re else {
        return String::new();
    };

    let mut links = Vec::new();
    let mut seen_syms: std::collections::HashSet<String> = std::collections::HashSet::new();

    let mut tried: std::collections::HashSet<(String, i64)> = std::collections::HashSet::new();
    // Equality on `files.path` uses its UNIQUE index; the graph stores `/` paths, a Windows-built one may hold `\`.
    let mut stmt = match conn.prepare(
        "SELECT s.name, s.kind, f.path, s.line,
                (SELECT count(DISTINCT r.caller_id) FROM refs r WHERE r.symbol_id = s.id AND r.caller_id != s.id)
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE f.path = ?1
           AND s.kind != 'module'
           AND s.line <= ?2
           AND (s.end_line IS NULL OR s.end_line >= ?2)
         ORDER BY s.line DESC LIMIT 1",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return String::new(),
    };

    for cap in re.captures_iter(digest) {
        if links.len() >= 3 {
            break;
        }
        let raw_path = cap.get(1).map_or("", |m| m.as_str()).replace('\\', "/");
        let path = raw_path.trim_start_matches("./");
        let Ok(line) = cap.get(2).map_or("", |m| m.as_str()).parse::<i64>() else {
            continue;
        };
        // The same `path:line` seen again resolves to the same row (or none): query once.
        if !tried.insert((path.to_string(), line)) {
            continue;
        }
        let mut lookup = |p: &str| -> Option<(String, String, String, i64, i64)> {
            stmt.query_row(rusqlite::params![p, line], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .ok()
        };
        let row = lookup(path).or_else(|| {
            path.contains('/')
                .then(|| lookup(&path.replace('/', "\\")))
                .flatten()
        });
        if let Some((name, kind, fpath, sline, callers)) = row {
            let key = format!("{name}@{fpath}:{sline}");
            if seen_syms.insert(key) {
                links.push(format!(
                    "  {} ({}, {}:{}, {} callers) -> `footnote code {}`",
                    name,
                    kind,
                    fpath.replace('\\', "/"),
                    sline,
                    callers,
                    name
                ));
            }
        }
    }

    if links.is_empty() {
        String::new()
    } else {
        format!("code graph:\n{}", links.join("\n"))
    }
}
