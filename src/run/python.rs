use super::*;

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
