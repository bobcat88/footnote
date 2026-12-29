//! The read-only `git:` pattern of `footnote_code(op="search")`: subcommand and flag allowlist, pathspec checks and
//! `.footnoteignore` filtering of the output.

use anyhow::{Context, Result, bail};
use footnote_code::unquote_git_path;
use std::path::{Path, PathBuf};

pub(super) fn validate_readonly_branch_or_tag(sub: &str, args: &[&str]) -> Result<()> {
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
            if let Some((flag, val)) = tok.split_once('=') {
                if eq_flags.contains(&flag) {
                    // Printing or sorting by the signature atom makes git verify signatures.
                    if (flag == "--sort" && val.contains("signature"))
                        || (flag == "--format"
                            && (val.contains("%(signature") || val.contains("%(*signature")))
                    {
                        bail!("git:{sub} disallowed signature atom: {tok}");
                    }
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

pub(super) fn is_outside_git_path_arg(tok: &str) -> bool {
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

pub(super) fn normalize_git_rel_path(raw: &str) -> Option<(PathBuf, bool)> {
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

pub(super) fn is_git_path_ignored(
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

pub(super) fn take_quoted_token(s: &str) -> Option<(&str, &str)> {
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

pub(super) fn expand_git_rename(spec: &str) -> Vec<String> {
    let s = spec.trim();
    let owned = take_quoted_token(s)
        .filter(|(_, rest)| rest.is_empty())
        .map(|(tok, _)| unquote_git_path(tok));
    let s = owned.as_deref().unwrap_or(s);
    if let Some(open) = s.find('{')
        && let Some(rel_close) = s[open + 1..].find('}')
    {
        let close = open + 1 + rel_close;
        let inner = &s[open + 1..close];
        if let Some((old, new)) = inner.split_once(" => ") {
            let prefix = &s[..open];
            let suffix = &s[close + 1..];
            let old = unquote_git_path(old);
            let new = unquote_git_path(new);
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

pub(super) fn strip_diff_ab_prefix(raw: &str) -> String {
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

pub(super) fn push_diff_git_header_paths(rest: &str, out: &mut Vec<String>) {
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

pub(super) fn is_commit_header_line(line: &str) -> bool {
    line.strip_prefix("commit ").is_some_and(|rest| {
        rest.split_whitespace()
            .next()
            .is_some_and(|h| h.len() >= 7 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

enum HunkRemaining {
    None,
    Unified { old: usize, new: usize },
    Combined { parents: Vec<usize>, new: usize },
}

impl HunkRemaining {
    fn has_remaining(&self) -> bool {
        match self {
            Self::None => false,
            Self::Unified { old, new } => *old > 0 || *new > 0,
            Self::Combined { parents, new } => *new > 0 || parents.iter().any(|&n| n > 0),
        }
    }

    fn consume_line(&mut self, line: &str) {
        if line.starts_with('\\') {
            return;
        }
        match self {
            Self::None => {}
            Self::Unified { old, new } => {
                if line.starts_with('+') {
                    *new = new.saturating_sub(1);
                } else if line.starts_with('-') {
                    *old = old.saturating_sub(1);
                } else if line.starts_with(' ') || line.is_empty() {
                    *old = old.saturating_sub(1);
                    *new = new.saturating_sub(1);
                }
                if *old == 0 && *new == 0 {
                    *self = Self::None;
                }
            }
            Self::Combined { parents, new } => {
                let n_parents = parents.len();
                let prefix = line.as_bytes();
                if prefix.len() >= n_parents
                    && prefix[..n_parents]
                        .iter()
                        .all(|&b| matches!(b, b' ' | b'+' | b'-'))
                {
                    let in_result = prefix[..n_parents].contains(&b'+')
                        || prefix[..n_parents].iter().all(|&b| b == b' ');
                    if in_result {
                        *new = new.saturating_sub(1);
                        for (j, &b) in prefix[..n_parents].iter().enumerate() {
                            if b == b' ' {
                                parents[j] = parents[j].saturating_sub(1);
                            }
                        }
                    } else {
                        for (j, &b) in prefix[..n_parents].iter().enumerate() {
                            if b == b'-' {
                                parents[j] = parents[j].saturating_sub(1);
                            }
                        }
                    }
                    if *new == 0 && parents.iter().all(|&n| n == 0) {
                        *self = Self::None;
                    }
                }
            }
        }
    }
}

fn parse_hunk_count(spec: &str) -> Option<usize> {
    match spec.split_once(',') {
        Some((_start, count)) => count.parse::<usize>().ok(),
        None => spec.parse::<usize>().ok().map(|_| 1),
    }
}

fn parse_hunk_header(line: &str) -> Option<HunkRemaining> {
    if let Some(rest) = line.strip_prefix("@@ ") {
        let (ranges, _) = rest.split_once(" @@")?;
        let mut parts = ranges.split_whitespace();
        let old = parse_hunk_count(parts.next()?.strip_prefix('-')?)?;
        let new = parse_hunk_count(parts.next()?.strip_prefix('+')?)?;
        return Some(if old == 0 && new == 0 {
            HunkRemaining::None
        } else {
            HunkRemaining::Unified { old, new }
        });
    }
    if let Some(rest) = line.strip_prefix("@@@ ") {
        let (ranges, _) = rest.split_once(" @@@")?;
        let mut parents = Vec::new();
        let mut new_count = None;
        for tok in ranges.split_whitespace() {
            if let Some(p) = tok.strip_prefix('-') {
                parents.push(parse_hunk_count(p)?);
            } else {
                let n = tok.strip_prefix('+')?;
                new_count = Some(parse_hunk_count(n)?);
            }
        }
        let new = new_count?;
        if parents.is_empty() {
            return None;
        }
        return Some(if new == 0 && parents.iter().all(|&n| n == 0) {
            HunkRemaining::None
        } else {
            HunkRemaining::Combined { parents, new }
        });
    }
    None
}

pub(super) fn is_stat_summary_line(line: &str) -> bool {
    let t = line.trim();
    t.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && (t.contains(" file changed") || t.contains(" files changed"))
}

pub(super) fn is_git_status_code(code: &str) -> bool {
    matches!(code, "A" | "M" | "D" | "T" | "U" | "X" | "B")
        || code
            .strip_prefix(['R', 'C'])
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn status_paths_ignored(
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

/// The option tokens, up to the `--` separator: what follows it is a path even when it looks like a flag.
fn before_separator<'a, 'b>(args: &'a [&'b str]) -> &'a [&'b str] {
    let end = args.iter().position(|a| *a == "--").unwrap_or(args.len());
    &args[..end]
}

/// Whether this query prints patches. Only then may the output filter trust `diff --git` and `@@` lines.
fn prints_patch(sub: &str, flags: &[&str]) -> bool {
    let flags = before_separator(flags);
    match sub {
        "diff" => true,
        "log" => flags.iter().any(|f| matches!(*f, "-p" | "--patch")),
        "show" => !flags.iter().any(|f| {
            matches!(
                *f,
                "-s" | "--no-patch" | "--stat" | "--name-only" | "--name-status"
            )
        }),
        _ => false,
    }
}

/// Whether a pretty format holds a `%G` placeholder (`%G?`, `%GS`, `%+GK`, ...), which makes git verify the commit's
/// signature. `%%` is a literal `%`, so `%%G` only prints text.
fn has_signature_placeholder(format: &str) -> bool {
    let mut rest = format;
    while let Some((_, after)) = rest.split_once('%') {
        if let Some(escaped) = after.strip_prefix('%') {
            rest = escaped;
        } else if after
            .strip_prefix(['+', '-', ' '])
            .unwrap_or(after)
            .starts_with('G')
        {
            return true;
        } else {
            rest = after;
        }
    }
    false
}

/// A `--format`/`--pretty` value may not verify signatures. It can also print arbitrary unindented lines, which forge diff
/// headers in front of a real patch: next to patch, stat or name output only the presets that indent the message (or
/// keep it behind the hash) pass.
fn validate_git_format(sub: &str, args: &[&str]) -> Result<()> {
    const SAFE_PRESETS: &[&str] = &["oneline", "short", "medium", "full", "fuller", "reference"];
    let flags = before_separator(args);
    let formats = || {
        flags.iter().filter_map(|tok| {
            tok.strip_prefix("--format=")
                .or_else(|| tok.strip_prefix("--pretty="))
                .map(|value| (*tok, value))
        })
    };
    if let Some((tok, _)) = formats().find(|(_, value)| has_signature_placeholder(value)) {
        bail!("git:{sub} disallowed signature placeholder %G: {tok}");
    }
    let prints_diff = prints_patch(sub, flags)
        || flags
            .iter()
            .any(|f| matches!(*f, "--stat" | "--name-only" | "--name-status"));
    if !prints_diff {
        return Ok(());
    }
    if let Some((tok, _)) = formats().find(|(_, value)| !SAFE_PRESETS.contains(value)) {
        bail!(
            "git:{sub} disallowed custom format with diff output: {tok} (use {}, or drop the diff output)",
            SAFE_PRESETS.join("|")
        );
    }
    Ok(())
}

pub(super) fn filter_git_output(
    canon_root: &Path,
    sub: &str,
    flags: &[&str],
    text: &str,
    ignore: &mut crate::grep::FootnoteIgnore,
) -> String {
    if !matches!(sub, "status" | "ls-files" | "diff" | "show" | "log") || text.is_empty() {
        return text.to_string();
    }
    let flags = before_separator(flags);
    let has_patch = prints_patch(sub, flags);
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
            if !has_graph {
                return s;
            }
            let bytes = s.as_bytes();
            let mut last_graph_end = 0;
            let mut i = 0;
            while i < bytes.len() {
                while i < bytes.len() && bytes[i] == b' ' {
                    i += 1;
                }
                let start = i;
                while i < bytes.len() && bytes[i] != b' ' {
                    i += 1;
                }
                if start == i {
                    break;
                }
                let tok = &bytes[start..i];
                let is_graph_tok = tok
                    .iter()
                    .all(|&b| matches!(b, b'*' | b'|' | b'/' | b'\\' | b'_'))
                    && tok.iter().any(|&b| matches!(b, b'*' | b'|' | b'/' | b'\\'));
                if !is_graph_tok {
                    break;
                }
                last_graph_end = i;
            }
            if last_graph_end == 0 {
                return s;
            }
            let after = &s[last_graph_end..];
            after.strip_prefix(' ').unwrap_or(after)
        }

        let mut in_diff = false;
        let mut in_hunk = false;
        let mut hunk = HunkRemaining::None;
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
            if in_diff && hunk.has_remaining() {
                hunk.consume_line(logical);
                diff_lines.push(line);
                continue;
            }
            let is_diff_start = has_patch
                && (logical.starts_with("diff --git ")
                    || logical.starts_with("diff --cc ")
                    || logical.starts_with("diff --combined "));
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
                hunk = HunkRemaining::None;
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
                    hunk = HunkRemaining::None;
                }
                dropped_stat = false;
                out.push(line);
                continue;
            }
            if in_diff {
                if let Some(parsed) = parse_hunk_header(logical) {
                    in_hunk = true;
                    hunk = parsed;
                } else if !in_hunk {
                    if let Some(p) = logical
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
                let unquoted = unquote_git_path(cleaned);
                let is_truncated = |p: &str| p.starts_with("...") || p.contains("/.../");
                if is_truncated(cleaned)
                    || is_truncated(&unquoted)
                    || expand_git_rename(cleaned).iter().any(|p| {
                        is_truncated(p) || is_git_path_ignored(ignore, canon_root, p, false)
                    })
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
                // `--graph` pads the lines of a root commit with spaces only, which `strip_graph` keeps.
                if parts.len() >= 2 && is_git_status_code(parts[0].trim_start()) {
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
                        && ((!has_graph && logical.starts_with("    "))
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

pub(super) fn validate_git_pathspec(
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
    // `HEAD^{/:}:path` and `HEAD@{10:00}:path` hide the path from the split on the first `:` below.
    if tok.contains('{') && tok.contains(':') {
        bail!("git: disallowed ':' combined with '{{' in {tok}");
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

/// The object type `spec` names, or `None` when git does not resolve it to an object.
fn git_object_type(canon_root: &Path, spec: &str) -> Result<Option<String>> {
    let cmd = footnote_core::git_command(canon_root).context("failed to configure git")?;
    match crate::git_query::run_git_command(
        cmd,
        &["cat-file", "-t", spec],
        std::time::Duration::from_secs(3),
    ) {
        Some((Some(0), out)) => Ok(Some(out.trim().to_string())),
        Some((Some(_), _)) => Ok(None),
        _ => bail!("git: could not check the object type of {spec}"),
    }
}

/// `git diff` on trees or blobs prints paths relative to the tree, or bare object ids, which `.footnoteignore` cannot
/// match. Only commits may be compared; a token git does not resolve is a worktree path, which the filter handles.
fn validate_git_diff_target(canon_root: &Path, tok: &str) -> Result<()> {
    if tok.starts_with('^') {
        bail!("git:diff disallowed revision exclusion: {tok}");
    }
    let mut specs = vec![tok];
    // Split like git: at the first `..`, then one more `.` for the symmetric form.
    if let Some((from, to)) = tok.split_once("..") {
        specs.push(from);
        specs.push(to.strip_prefix('.').unwrap_or(to));
    }
    for spec in specs.into_iter().filter(|s| !s.is_empty()) {
        let mut obj_type = git_object_type(canon_root, spec)?;
        if obj_type.as_deref() == Some("tag") {
            obj_type = git_object_type(canon_root, &format!("{spec}^{{}}"))?;
        }
        if let Some(other) = obj_type.filter(|t| t != "commit") {
            bail!("git:diff disallowed {other} target: {tok} (compare commits, then `-- <path>`)");
        }
    }
    Ok(())
}

/// Checks a `git:show` target and returns its object type: `commit`, `tag` (of a commit) or `blob`.
fn validate_git_show_target(
    canon_root: &Path,
    tok: &str,
    ignore: &mut crate::grep::FootnoteIgnore,
) -> Result<String> {
    let Some(obj_type) = git_object_type(canon_root, tok)? else {
        bail!("git:show disallowed or unrecognized target: {tok}");
    };
    match obj_type.as_str() {
        "commit" => Ok(obj_type),
        "tag" => {
            let peeled = format!("{tok}^{{}}");
            let peeled_type = git_object_type(canon_root, &peeled)?.unwrap_or_default();
            if peeled_type == "commit" {
                Ok(obj_type)
            } else {
                bail!("git:show disallowed tag target of type {peeled_type}: {tok}");
            }
        }
        "blob" => {
            let Some((_, path)) = tok.split_once(':') else {
                bail!("git:show disallowed raw blob target: {tok}");
            };
            if path.is_empty() || is_git_path_ignored(ignore, canon_root, path, false) {
                bail!("git:show disallowed path matching .footnoteignore: {tok}");
            }
            Ok(obj_type)
        }
        other => bail!("git:show disallowed object type {other}: {tok}"),
    }
}

/// `status` and `diff` recurse into submodules, running the clean filters from a submodule's own
/// config (#1113). Never do that for a scanned repository.
pub(super) fn submodule_guard_args(sub: &str) -> &'static [&'static str] {
    if matches!(sub, "status" | "diff") {
        &["--ignore-submodules=all"]
    } else {
        &[]
    }
}

pub(super) fn git_command_for(canon_root: &Path, sub: &str) -> Result<std::process::Command> {
    let mut cmd = footnote_core::git_command(canon_root).context("failed to configure git")?;
    if sub == "status" {
        cmd.env("LC_ALL", "C");
    }
    Ok(cmd)
}

#[cfg(test)]
pub(super) fn run_git_readonly(canon_root: &Path, raw_args: &str) -> Result<String> {
    run_git_readonly_bounded(canon_root, raw_args).map(|(out, _)| out)
}

pub(super) fn run_git_readonly_bounded(
    canon_root: &Path,
    raw_args: &str,
) -> Result<(String, bool)> {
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
    let mut has_log_graph = false;
    let mut has_log_patch = false;
    let mut args: Vec<String> = tokens[1..].iter().map(ToString::to_string).collect();
    let mut show_targets = 0;
    let mut show_blob = false;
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
                if sub == "log" {
                    if tok == "--graph" {
                        has_log_graph = true;
                    } else if matches!(tok, "-p" | "--patch") {
                        has_log_patch = true;
                    }
                }
            }
        } else {
            validate_git_pathspec(canon_root, tok, &mut ignore)?;
            if sub == "show" && !after_sep {
                show_targets += 1;
                match validate_git_show_target(canon_root, tok, &mut ignore)?.as_str() {
                    "blob" => show_blob = true,
                    // A tag message is printed unindented, so it could forge diff headers: show the commit alone.
                    "tag" if prints_patch(sub, &tokens[1..]) => {
                        args[i - 1] = format!("{tok}^{{commit}}");
                    }
                    _ => {}
                }
            } else if sub == "diff" && !after_sep {
                validate_git_diff_target(canon_root, tok)?;
            }
        }
        i += 1;
    }
    if show_blob && show_targets > 1 {
        // File content is printed unindented too, so it must not come before a commit's patch.
        bail!("git:show disallowed file target combined with other targets");
    }
    if matches!(sub, "log" | "show") {
        validate_git_format(sub, &tokens[1..])?;
    }
    if has_log_graph && has_log_patch {
        bail!("git:log disallowed --graph combined with -p/--patch");
    }
    if matches!(sub, "status" | "diff" | "ls-files") {
        let untrusted = crate::git_query::has_untrusted_filter(|cfg_args| {
            let cmd = footnote_core::git_command(canon_root).ok()?;
            crate::git_query::run_git_command(cmd, cfg_args, std::time::Duration::from_secs(3))
        });
        if untrusted {
            bail!("git:{sub} refused in repository with custom git filter.* driver");
        }
    }
    let mut git_args = vec!["--no-pager"];
    if matches!(sub, "diff" | "show" | "log") {
        git_args.extend([
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.noprefix=false",
        ]);
    }
    git_args.push(sub);
    git_args.extend(submodule_guard_args(sub));
    if matches!(sub, "diff" | "show" | "log") {
        git_args.push("--no-ext-diff");
        git_args.push("--no-textconv");
        git_args.push("--src-prefix=a/");
        git_args.push("--dst-prefix=b/");
        if before_separator(&tokens[1..]).contains(&"--stat") {
            git_args.push("--stat-width=8192");
            git_args.push("--stat-name-width=8100");
            git_args.push("--stat-graph-width=40");
        }
    }
    if matches!(sub, "show" | "log") && prints_patch(sub, &tokens[1..]) {
        // Overrides a custom `format.pretty` from git config; a preset in the query still wins.
        git_args.push("--pretty=medium");
    }
    git_args.extend(args.iter().map(String::as_str));
    let cmd = git_command_for(canon_root, sub)?;
    let Some((code, text)) =
        crate::git_query::run_git_command(cmd, &git_args, std::time::Duration::from_secs(3))
    else {
        bail!("git:{sub} failed or timed out after 3s");
    };
    let (body, truncated) = match code {
        Some(0) => (text.as_str(), false),
        Some(n) => bail!("git:{sub} exited with status {n}"),
        None => {
            // Output hit the 512 KiB cap; drop any partial trailing line before ignore filtering.
            let complete = text.rfind('\n').map_or("", |idx| &text[..=idx]);
            (complete, true)
        }
    };
    Ok((
        filter_git_output(canon_root, sub, &tokens[1..], body, &mut ignore),
        truncated,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_git_rename_unquotes_whole_and_brace_sides() {
        assert_eq!(
            expand_git_rename("\"dir/{a\\303\\251 => b\\303\\251}.rs\""),
            vec!["dir/aé.rs", "dir/bé.rs"]
        );
        assert_eq!(
            expand_git_rename("dir/{\"a\\t1.rs\" => \"b\\t2.rs\"}"),
            vec!["dir/a\t1.rs", "dir/b\t2.rs"]
        );
        assert_eq!(
            expand_git_rename("\"old name\" => \"new name\""),
            vec!["old name", "new name"]
        );
        assert_eq!(
            expand_git_rename("src/{ => sub}/file.rs"),
            vec!["src/file.rs", "src/sub/file.rs"]
        );
    }
}
