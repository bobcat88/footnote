//! Validation, staging, atomic commit, and rewrite-budget guards for agent skill revisions.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::review::DIFF_CELLS;
use super::{
    Origin, Provenance, copy_skill, fits, history, inside, live, next_revision, write_json,
};

/// SKILL.md description, as the Agent Skills format allows it.
pub(super) const MAX_DESCRIPTION: usize = 1024;
/// SKILL.md lines, as the Agent Skills format recommends.
pub(super) const MAX_LINES: usize = 500;

/// The skill-check rules an agent's change must pass (`skills/write-a-skill/scripts/skill-check`, its FAIL rules): a
/// description of at most 1024 characters, a SKILL.md of at most 500 lines, and relative links in Markdown files that
/// resolve to a file inside the skill.
pub(super) fn lint(files: &Path) -> Result<()> {
    let md = fs::read_to_string(files.join("SKILL.md"))?;
    let (_, desc) = crate::skills::front_matter(&md).context("SKILL.md has no description")?;
    ensure!(
        desc.chars().count() <= MAX_DESCRIPTION,
        "the description is {} characters (at most {MAX_DESCRIPTION})",
        desc.chars().count()
    );
    ensure!(
        md.lines().count() <= MAX_LINES,
        "SKILL.md is {} lines (at most {MAX_LINES}); move detail to references/",
        md.lines().count()
    );
    for e in walkdir::WalkDir::new(files) {
        let e = e?;
        if !e.file_type().is_file()
            || e.path()
                .extension()
                .is_none_or(|x| !x.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        let text = fs::read_to_string(e.path())?;
        let dir = e.path().parent().unwrap_or(files);
        for target in md_links(&text) {
            let resolved = normalize(&dir.join(&target));
            ensure!(
                resolved.starts_with(normalize(files)) && resolved.is_file(),
                "{} links to {target}, which is not a file in the skill",
                e.path().strip_prefix(files).unwrap_or(e.path()).display()
            );
        }
    }
    Ok(())
}

/// Relative link targets of a Markdown text: `](target)` without a scheme, anchor removed.
pub(super) fn md_links(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(i) = rest.find("](") {
        rest = &rest[i + 2..];
        let end = rest
            .find([')', ' ', '\t', '\r', '\n'])
            .unwrap_or(rest.len());
        let target = rest[..end].split(['#', '?']).next().unwrap_or_default();
        let scheme = target
            .split_once(':')
            .is_some_and(|(s, _)| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic()));
        if !target.is_empty() && !scheme {
            out.push(target.to_string());
        }
    }
    out
}

/// `a/./b/../c` as `a/c`, without touching the disk.
pub(super) fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

pub(super) fn stage_and_validate(
    name: &str,
    from: Option<&Path>,
    changes: &Map<String, Value>,
    origin: Origin,
    files: &Path,
) -> Result<()> {
    match from {
        Some(from) => copy_skill(from, files)?,
        None => fs::create_dir_all(files)?,
    }
    for (rel, content) in changes {
        let path = files.join(inside(rel)?);
        match content {
            Value::String(text) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, text)?;
            }
            Value::Null if path.is_file() => fs::remove_file(&path)?,
            Value::Null => {}
            _ => bail!("{rel}: new content is a string, or null to delete the file"),
        }
    }
    let md = fs::read_to_string(files.join("SKILL.md")).context("a skill needs a SKILL.md")?;
    let (found, _) = crate::skills::front_matter(&md)
        .context("SKILL.md needs front matter with a name and a description")?;
    ensure!(found == name, "SKILL.md names `{found}`, not `{name}`");
    fits(files)?; // the caps apply to the result too
    if origin == Origin::Agent {
        lint(files)?;
    }
    Ok(())
}

/// Records a new revision: the files of `from` (when given) with `changes` applied on top, checked, then made live unless
/// it waits for review.
#[allow(clippy::too_many_arguments)]
pub(super) fn commit(
    state: &Path,
    name: &str,
    scope: &str,
    from: Option<&Path>,
    changes: &Map<String, Value>,
    reason: &str,
    origin: Origin,
    make_live: bool,
    provenance: &Provenance,
) -> Result<u64> {
    let stem = crate::skills::file_stem(name);
    let hist = history(state, scope, &stem);
    let n = next_revision(&hist);
    let rev = hist.join(n.to_string());
    let files = rev.join("files");
    if let Err(e) = stage_and_validate(name, from, changes, origin, &files) {
        let _ = fs::remove_dir_all(&rev);
        return Err(e);
    }
    let at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let prov = provenance.normalized();
    let mut rev_meta = json!({
        "revision": n, "at": at, "reason": reason,
        "by": if origin == Origin::Agent { "agent" } else { "user" },
        "status": if make_live { "live" } else { "pending" },
        "changed": changes.keys().collect::<Vec<_>>(),
    });
    if let Some(agent) = prov.agent {
        rev_meta["agent"] = json!(agent);
    }
    if let Some(model) = prov.model {
        rev_meta["model"] = json!(model);
    }
    if let Some(session) = prov.session {
        rev_meta["session"] = json!(session);
    }
    if make_live && let Err(e) = make_live_from(&files, &live(state, scope, &stem)) {
        let _ = fs::remove_dir_all(&rev);
        return Err(e);
    }
    write_json(&rev.join("meta.json"), &rev_meta)?;
    Ok(n)
}

pub(super) fn rename_dir_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    for delay_ms in [5u64, 10, 15, 20] {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if footnote_core::state::is_windows_sharing_or_lock_error(&err) => {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            Err(err) => return Err(err),
        }
    }
    fs::rename(from, to)
}

pub(super) fn make_live_from(files: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().context("live skill path needs a parent")?;
    footnote_core::no_links(parent)?;
    fs::create_dir_all(parent)?;
    footnote_core::no_links(parent)?;
    footnote_core::no_links(target)?;

    let stem = target
        .file_name()
        .and_then(|n| n.to_str())
        .context("live skill path needs a file name")?;
    let staging_dir = tempfile::Builder::new()
        .prefix(&format!(".{stem}.staging-"))
        .tempdir_in(parent)?;
    let staging_name = staging_dir
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .context("staging skill path needs a file name")?
        .to_string();
    let backup = parent.join(staging_name.replacen(".staging-", ".old-", 1));

    copy_skill(files, staging_dir.path())?;
    let staging = staging_dir.keep();

    let had_target = fs::symlink_metadata(target).is_ok();
    if had_target && let Err(e) = rename_dir_with_retry(target, &backup) {
        let _ = fs::remove_dir_all(&staging);
        return Err(e.into());
    }

    if let Err(e) = rename_dir_with_retry(&staging, target) {
        if had_target {
            let _ = rename_dir_with_retry(&backup, target);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(e.into());
    }

    if had_target {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

/// The most lines of one Markdown file (`SKILL.md` or a reference) an agent's prose change may change and still go live without review (#470): the larger of
/// `REWRITE_FLOOR` and a `REWRITE_SHARE`th of the live file. Measured on the two edits of
/// `BENCHMARKS.md` (#456/#470): fixing the one wrong step changed 2 lines (1 out, 1 in), and the
/// unrelated step each session added made 3. The floor of 6 lets a fix to one step of up to 3 lines through; the quarter
/// holds back edits that rewrite much of a longer skill. A one-line unrelated addition still passes: the request text keeps
/// those out, and trials (#447) catch what does harm.
pub(super) const REWRITE_FLOOR: usize = 6;
pub(super) const REWRITE_SHARE: usize = 4;

pub(super) fn rewrite_limit(live_lines: usize) -> usize {
    REWRITE_FLOOR.max(live_lines / REWRITE_SHARE)
}

/// A line as compared for the rewrite limit: trailing whitespace dropped, and a numbered list item's number replaced by
/// `#`, so renumbering the steps after an inserted one does not count as changing them.
pub(super) fn compared(line: &str) -> String {
    let line = line.trim_end();
    let body = line.trim_start();
    let indent = &line[..line.len() - body.len()];
    let digits = body.len() - body.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let rest = &body[digits..];
    if digits > 0 && (rest.starts_with(". ") || rest.starts_with(") ")) {
        format!("{indent}#{rest}")
    } else {
        line.to_string()
    }
}

/// Lines removed plus lines added between two texts, by longest common subsequence on `compared` lines.
/// Identical leading and trailing lines are trimmed first so small edits in large skills stay inside the diff table cap.
pub(super) fn changed_lines(a: &str, b: &str) -> usize {
    let (a, b): (Vec<String>, Vec<String>) = (
        a.lines().map(compared).collect(),
        b.lines().map(compared).collect(),
    );
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    if a.len().saturating_mul(b.len()) > DIFF_CELLS {
        return a.len() + b.len();
    }
    let mut row = vec![0usize; b.len() + 1];
    for x in a {
        let mut diag = 0;
        for (j, y) in b.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = if x == y { diag + 1 } else { up.max(row[j]) };
            diag = up;
        }
    }
    let common = row[b.len()];
    a.len() + b.len() - 2 * common
}

/// When an agent's change rewrites more of a live Markdown file than `rewrite_limit` allows: the file with the most changed
/// lines, what it changes, and the limit. Every Markdown file is measured against its own live text, as `SKILL.md` is,
/// because a reference file is loaded as instructions too (#572). A new file counts all its lines, a deleted one all of
/// its old lines. The aggregate also measures all changed Markdown against all live Markdown lines.
/// A skill with no live version yet has nothing to measure against.
pub(super) fn rewrite(from: Option<&Path>, changes: &Map<String, Value>) -> Option<Value> {
    let from = from?;
    let mut total_changed = 0;
    let per_file = changes
        .iter()
        .filter(|(k, _)| is_markdown(k))
        .filter_map(|(k, v)| {
            let rel = inside(k).ok()?;
            let old = footnote_core::bounded_read(&from.join(&rel))
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_default();
            let (n, limit) = (
                changed_lines(&old, v.as_str().unwrap_or_default()),
                rewrite_limit(old.lines().count()),
            );
            total_changed += n;
            (n > limit).then(|| {
                let file = rel.to_string_lossy().replace('\\', "/");
                json!({"file": file, "changed_lines": n, "limit": limit, "lines": old.lines().count()})
            })
        })
        .max_by_key(|r| r["changed_lines"].as_u64());
    if per_file.is_some() {
        return per_file;
    }
    let live_lines: usize = walkdir::WalkDir::new(from)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && is_markdown(&e.path().to_string_lossy()))
        .filter(|e| {
            footnote_core::no_links_leaf_meta(e.path()).is_ok_and(|r| r.is_ok_and(|m| m.is_file()))
        })
        .filter_map(|e| {
            footnote_core::bounded_read(e.path())
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
        })
        .map(|text| text.lines().count())
        .sum();
    let limit = rewrite_limit(live_lines);
    (total_changed > limit).then(|| {
        json!({"scope": "aggregate", "changed_lines": total_changed, "limit": limit, "lines": live_lines})
    })
}

pub(super) fn is_markdown(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|x| x.eq_ignore_ascii_case("md"))
}

/// A change that only touches Markdown: instructions, not code.
pub(super) fn prose_only(changes: &Map<String, Value>) -> bool {
    changes.keys().all(|k| is_markdown(k))
}
