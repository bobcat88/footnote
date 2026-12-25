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

pub(super) fn run_git_readonly(canon_root: &Path, raw_args: &str) -> Result<String> {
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
