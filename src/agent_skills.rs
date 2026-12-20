//! The agent skill layer (#444): versions of skills adapted from use, served in place of the curated skill of the same
//! name. The curated skill is never written: the first revision copies it, and later revisions change the copy.
//!
//! Layout under `<state>/skills/agent/`:
//! - `global/<name>/`, `project-<project>/<name>/`: the live files the agent reads (absent once dropped). The folder keeps
//!   the skill's name, so the outcome log (#443) recognizes its `SKILL.md` and `scripts/`.
//! - `.history/<scope>/<name>/skill.json`: name, scope, `base` (`<curated name>@<sha256 of its SKILL.md>`), the curated
//!   folder, the live revision and whether it was dropped.
//! - `.history/<scope>/<name>/<n>/files/` and `<n>/meta.json`: every revision in full, with its reason. Nothing deletes one.
//! - `.docs/`, `../agent.db`, `../agent.json`: the `agent` theme's index of live skills, rebuilt after each change.
//!
//! A project's version is served in that project only, before the version for every project.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// The reserved theme the agent layer is indexed under.
pub const THEME: &str = "agent";
/// Caps on one skill: a skill is instructions and small scripts, not a project.
const MAX_FILES: usize = 200;
/// Revisions kept per skill; older ones that are not live, pending or on trial are deleted.
const MAX_REVISIONS: usize = 50;
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const TAINT_FILE: &str = ".tainted-sessions.json";
const TAINT_LOCK: &str = ".tainted-sessions.lock";
const TAINT_TTL_SECS: u64 = 7 * 86_400;
const MAX_TAINTED_SESSIONS: usize = 200;
const MAX_SOURCE_LEN: usize = 120;

fn clean_taint_source(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_SOURCE_LEN)
        .collect();
    if cleaned.is_empty() {
        "external_tool".into()
    } else {
        cleaned
    }
}

fn merge_taint_sources(existing: Option<&str>, new_source: &str) -> String {
    let Some(prev) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return new_source.to_string();
    };
    let mut parts: Vec<&str> = prev
        .split(", ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.iter().any(|p| p.eq_ignore_ascii_case(new_source)) {
        return prev.chars().take(MAX_SOURCE_LEN).collect();
    }
    parts.push(new_source);
    let mut out = String::new();
    for p in parts {
        let sep = if out.is_empty() { "" } else { ", " };
        if out.chars().count() + sep.len() + p.chars().count() <= MAX_SOURCE_LEN {
            out.push_str(sep);
            out.push_str(p);
        } else {
            break;
        }
    }
    if out.is_empty() {
        new_source.to_string()
    } else {
        out
    }
}

/// Record that `session_id` read untrusted external content (for example web fetch/search, an external MCP tool, or a
/// shell download command), so later agent skill edits from that session wait for review (#58).
pub fn mark_session_untrusted(
    state: &Path,
    session_id: &str,
    scope: &str,
    source: &str,
) -> Result<()> {
    mark_session_untrusted_at(state, session_id, scope, source, footnote_core::now_secs())
}

fn mark_session_untrusted_at(
    state: &Path,
    session_id: &str,
    scope: &str,
    source: &str,
    now_secs: u64,
) -> Result<()> {
    let Some(sid) = Provenance::clean(Some(session_id)) else {
        return Ok(());
    };
    let dir = root(state);
    footnote_core::state::ensure_private_dir(&dir)?;
    let lock_path = dir.join(TAINT_LOCK);
    footnote_core::no_links(&lock_path)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.lock()?;
    // A link swapped in during the wait must not redirect the writes below.
    footnote_core::no_links(&lock_path)?;
    let path = dir.join(TAINT_FILE);
    footnote_core::no_links(&path)?;
    let mut sessions: Map<String, Value> = read_json(&path)
        .and_then(|v| v.get("sessions").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    sessions.retain(|_, v| {
        v["at_unix"]
            .as_u64()
            .is_some_and(|at| now_secs.saturating_sub(at) <= TAINT_TTL_SECS)
    });
    let clean_src = clean_taint_source(source);
    let merged = merge_taint_sources(
        sessions.get(&sid).and_then(|v| v["source"].as_str()),
        &clean_src,
    );
    let scope_val = Provenance::clean(Some(scope)).unwrap_or_else(|| "global".into());
    let next_seq = sessions
        .values()
        .filter_map(|v| v["seq"].as_u64())
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    sessions.insert(
        sid,
        json!({
            "source": merged,
            "scope": scope_val,
            "at_unix": now_secs,
            "seq": next_seq,
        }),
    );
    if sessions.len() > MAX_TAINTED_SESSIONS {
        let mut by_age: Vec<(u64, u64, String)> = sessions
            .iter()
            .map(|(k, v)| {
                (
                    v["at_unix"].as_u64().unwrap_or(0),
                    v["seq"].as_u64().unwrap_or(0),
                    k.clone(),
                )
            })
            .collect();
        by_age.sort();
        let drop_n = sessions.len() - MAX_TAINTED_SESSIONS;
        for (_, _, k) in by_age.into_iter().take(drop_n) {
            sessions.remove(&k);
        }
    }
    let bytes = serde_json::to_vec_pretty(&json!({"sessions": sessions}))?;
    crate::atomic::write_bytes_atomic(&path, &bytes)?;
    lock.unlock()?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum SessionReview {
    Untrusted(String),
    Unverified,
}

#[cfg(test)]
pub fn session_untrusted_source(state: &Path, session_id: &str) -> Option<String> {
    match session_review(state, Some(session_id), footnote_core::now_secs()) {
        Some(SessionReview::Untrusted(source)) => Some(source),
        _ => None,
    }
}

// Check session records across scopes, including when the proposing session is unknown.
fn session_review(state: &Path, session_id: Option<&str>, now_secs: u64) -> Option<SessionReview> {
    let dir = root(state);
    let path = dir.join(TAINT_FILE);
    if !path.is_file() {
        return None;
    }
    let _lock = fs::OpenOptions::new()
        .read(true)
        .open(dir.join(TAINT_LOCK))
        .ok()
        .and_then(|f| f.lock_shared().ok().map(|_| f));
    let records = read_json(&path)?;
    let sessions = records["sessions"].as_object()?;
    let recent = |entry: &Value| {
        entry["at_unix"]
            .as_u64()
            .is_some_and(|at| now_secs.saturating_sub(at) <= TAINT_TTL_SECS)
    };
    if let Some(sid) = Provenance::clean(session_id) {
        let entry = sessions.get(&sid).filter(|entry| recent(entry))?;
        Some(SessionReview::Untrusted(clean_taint_source(
            entry["source"].as_str()?,
        )))
    } else {
        sessions
            .values()
            .any(recent)
            .then_some(SessionReview::Unverified)
    }
}

fn root(state: &Path) -> PathBuf {
    crate::skills::dir(state).join(THEME)
}

fn scope_dir(scope: &str) -> String {
    if scope == "global" {
        "global".into()
    } else {
        format!("project-{}", crate::skills::file_stem(scope))
    }
}

fn live(state: &Path, scope: &str, stem: &str) -> PathBuf {
    root(state).join(scope_dir(scope)).join(stem)
}

fn history(state: &Path, scope: &str, stem: &str) -> PathBuf {
    root(state)
        .join(".history")
        .join(scope_dir(scope))
        .join(stem)
}

fn check(name: &str, scope: &str) -> Result<String> {
    ensure!(
        !name.trim().is_empty() && name.len() <= 100,
        "a skill name has 1 to 100 characters"
    );
    ensure!(
        !scope.trim().is_empty() && scope.len() <= 100 && !scope.chars().any(char::is_control),
        "scope is \"global\" or a project name"
    );
    Ok(crate::skills::file_stem(name))
}

fn sha256(path: &Path) -> Option<String> {
    footnote_core::no_links(path).ok()?;
    let bytes = footnote_core::bounded_read(path).ok()?;
    Some(footnote_core::hash(&bytes))
}

fn read_json(path: &Path) -> Option<Value> {
    footnote_core::no_links(path).ok()?;
    serde_json::from_slice(&footnote_core::bounded_read(path).ok()?).ok()
}

/// Writes JSON through a temp file and a rename, so a concurrent reader sees the old or the new file, never a torn one.
fn write_json(path: &Path, v: &Value) -> Result<()> {
    crate::atomic::write_bytes_atomic(path, &serde_json::to_vec_pretty(v)?)
        .with_context(|| format!("writing {}", path.display()))
}

const SKILL_LOCK: &str = ".lock";

/// Holds one skill's exclusive lock until dropped (the file closes, which releases it). Every mutation of a skill takes
/// it, so revision numbers, `skill.json` and the live folder change one writer at a time, across processes too (#265).
/// Not re-entrant: a function that holds it calls only `_locked` helpers.
struct SkillLock {
    _file: fs::File,
}

fn lock_skill(state: &Path, scope: &str, stem: &str) -> Result<SkillLock> {
    let dir = history(state, scope, stem);
    footnote_core::state::ensure_private_dir(&dir)?;
    let lock_path = dir.join(SKILL_LOCK);
    footnote_core::no_links(&lock_path)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    file.lock()?;
    footnote_core::no_links(&lock_path)?;
    Ok(SkillLock { _file: file })
}

/// A path inside a skill folder: relative, plain components only.
fn inside(rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    ensure!(
        !rel.is_empty()
            && p.components().all(|c| match c {
                Component::Normal(s) => !s.to_string_lossy().starts_with(['.', '_']),
                _ => false,
            })
            && !rel.contains(':'),
        "{rel}: a skill file is a relative path inside the skill's folder"
    );
    let mut components = p.components();
    if let Some(Component::Normal(name)) = components.next()
        && name.eq_ignore_ascii_case("SKILL.md")
        && components.next().is_none()
    {
        return Ok(PathBuf::from("SKILL.md"));
    }
    Ok(p.to_path_buf())
}

/// Copies a skill folder, leaving out names that start with `_` or `.` (maintainer notes, VCS folders) and anything that is
/// not a plain file or folder. Refuses a folder past the caps.
fn copy_skill(from: &Path, to: &Path) -> Result<()> {
    let (mut files, mut bytes) = (0usize, 0u64);
    fs::create_dir_all(to)?;
    let walk = walkdir::WalkDir::new(from).min_depth(1).into_iter();
    for e in walk.filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !n.starts_with('_') && !n.starts_with('.') && n != "node_modules"
    }) {
        let e = e?;
        let rel = e.path().strip_prefix(from)?;
        if e.file_type().is_dir() {
            fs::create_dir_all(to.join(rel))?;
        } else if e.file_type().is_file() {
            files += 1;
            bytes += e.metadata()?.len();
            ensure!(
                files <= MAX_FILES && bytes <= MAX_BYTES,
                "{}: a skill holds at most {MAX_FILES} files and {} MB",
                from.display(),
                MAX_BYTES / 1024 / 1024
            );
            fs::copy(e.path(), to.join(rel))?;
        }
    }
    Ok(())
}

/// Refuses a skill folder past the caps.
fn fits(dir: &Path) -> Result<()> {
    let (mut files, mut bytes) = (0usize, 0u64);
    for e in walkdir::WalkDir::new(dir).min_depth(1) {
        let e = e?;
        if e.file_type().is_file() {
            files += 1;
            bytes += e.metadata()?.len();
        }
    }
    ensure!(
        files <= MAX_FILES && bytes <= MAX_BYTES,
        "a skill holds at most {MAX_FILES} files and {} MB",
        MAX_BYTES / 1024 / 1024
    );
    Ok(())
}

/// The curated skill of that name: its theme and the folder holding its `SKILL.md`.
fn curated(state: &Path, name: &str) -> Option<(String, PathBuf)> {
    crate::skills::themes_on(state)
        .into_iter()
        .filter(|(theme, _)| theme != THEME)
        .find_map(|(theme, map)| {
            let skill = map.values().find(|s| s["name"] == name)?;
            let md = PathBuf::from(skill["path"].as_str()?);
            Some((theme, md.parent()?.to_path_buf()))
        })
}

fn next_revision(hist: &Path) -> u64 {
    fs::read_dir(hist)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_string_lossy().parse::<u64>().ok())
        .max()
        .unwrap_or(0)
        + 1
}

/// The agent layer holds at most `MAX_SKILLS` skills, live or waiting for review, so a flood of new names cannot fill it or
/// make `reindex` fail after files are written. Checked for a skill that is neither live nor waiting yet, before anything is
/// written. shortcut: the count is read without a lock across skills, so two racing creations can pass together by one;
/// `reindex` still refuses past the limit.
fn ensure_room(state: &Path, meta: Option<&Value>) -> Result<()> {
    if meta.is_some_and(|m| m["dropped"] == false || !m["pending"].is_null()) {
        return Ok(());
    }
    let held = all(state)
        .iter()
        .filter(|m| m["dropped"] == false || !m["pending"].is_null())
        .count();
    ensure!(
        held < crate::skills::MAX_SKILLS,
        "the agent layer holds at most {} skills, live or waiting for review: drop some first",
        crate::skills::MAX_SKILLS
    );
    Ok(())
}

/// Deletes the oldest revisions past `MAX_REVISIONS`, never the live one, the one waiting for review or the two a trial
/// compares.
fn prune_revisions(hist: &Path, meta: &Value) {
    let keep: Vec<u64> = [
        &meta["revision"],
        &meta["pending"]["revision"],
        &meta["trial"]["revision"],
        &meta["trial"]["previous"],
    ]
    .into_iter()
    .filter_map(Value::as_u64)
    .collect();
    let mut found: Vec<u64> = fs::read_dir(hist)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_string_lossy().parse().ok())
        .collect();
    found.sort_unstable();
    let excess = found.len().saturating_sub(MAX_REVISIONS);
    for n in found.into_iter().filter(|n| !keep.contains(n)).take(excess) {
        let _ = fs::remove_dir_all(hist.join(n.to_string()));
    }
}

/// Who asked for a change. An agent's change also passes `lint`, and one that touches anything but Markdown waits for the
/// user's review (#445).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    User,
    Agent,
}

/// Optional attribution for a skill revision (#59): proposing agent, model id, and session id when known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Provenance {
    pub agent: Option<String>,
    pub model: Option<String>,
    pub session: Option<String>,
}

const MAX_PROVENANCE_LEN: usize = 120;

impl Provenance {
    fn clean(value: Option<&str>) -> Option<String> {
        let trimmed = value?.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("unknown")
            || trimmed.chars().any(char::is_control)
        {
            return None;
        }
        Some(trimmed.chars().take(MAX_PROVENANCE_LEN).collect())
    }

    pub fn normalized(&self) -> Self {
        Self {
            agent: Self::clean(self.agent.as_deref()),
            model: Self::clean(self.model.as_deref()),
            session: Self::clean(self.session.as_deref()),
        }
    }
}

/// SKILL.md description, as the Agent Skills format allows it.
const MAX_DESCRIPTION: usize = 1024;
/// SKILL.md lines, as the Agent Skills format recommends.
const MAX_LINES: usize = 500;

/// The skill-check rules an agent's change must pass (`skills/write-a-skill/scripts/skill-check`, its FAIL rules): a
/// description of at most 1024 characters, a SKILL.md of at most 500 lines, and relative links in Markdown files that
/// resolve to a file inside the skill.
fn lint(files: &Path) -> Result<()> {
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
fn md_links(text: &str) -> Vec<String> {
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
fn normalize(p: &Path) -> PathBuf {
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

fn stage_and_validate(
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
fn commit(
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

fn rename_dir_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    for delay_ms in [5u64, 10, 15, 20] {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            Err(err) => return Err(err),
        }
    }
    fs::rename(from, to)
}

fn make_live_from(files: &Path, target: &Path) -> Result<()> {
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
const REWRITE_FLOOR: usize = 6;
const REWRITE_SHARE: usize = 4;

fn rewrite_limit(live_lines: usize) -> usize {
    REWRITE_FLOOR.max(live_lines / REWRITE_SHARE)
}

/// A line as compared for the rewrite limit: trailing whitespace dropped, and a numbered list item's number replaced by
/// `#`, so renumbering the steps after an inserted one does not count as changing them.
fn compared(line: &str) -> String {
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
fn changed_lines(a: &str, b: &str) -> usize {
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
/// its old lines. A skill with no live version yet has nothing to measure against.
fn rewrite(from: Option<&Path>, changes: &Map<String, Value>) -> Option<Value> {
    let from = from?;
    changes
        .iter()
        .filter(|(k, _)| is_markdown(k))
        .filter_map(|(k, v)| {
            let rel = inside(k).ok()?;
            let old = fs::read_to_string(from.join(&rel)).unwrap_or_default();
            let (n, limit) = (
                changed_lines(&old, v.as_str().unwrap_or_default()),
                rewrite_limit(old.lines().count()),
            );
            (n > limit).then(|| {
                let file = rel.to_string_lossy().replace('\\', "/");
                json!({"file": file, "changed_lines": n, "limit": limit, "lines": old.lines().count()})
            })
        })
        .max_by_key(|r| r["changed_lines"].as_u64())
}

fn is_markdown(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|x| x.eq_ignore_ascii_case("md"))
}

/// A change that only touches Markdown: instructions, not code.
fn prose_only(changes: &Map<String, Value>) -> bool {
    changes.keys().all(|k| is_markdown(k))
}

fn meta_path(state: &Path, scope: &str, stem: &str) -> PathBuf {
    history(state, scope, stem).join("skill.json")
}

/// Changes a skill in the agent layer. The first change copies the curated skill of that name, if any, as a revision of its
/// own; a skill with no curated original starts from `changes`, which must then hold its `SKILL.md`. `changes` maps a path
/// inside the skill folder to its new text, or to null to delete that file.
///
/// The user's change is live at once. An agent's change must also pass `lint`; when it touches anything but Markdown, or
/// changes more of any Markdown file than `rewrite_limit` allows, it is kept as a pending revision, not served, until the user
/// approves it, and no other agent change is taken meanwhile.
pub fn change(
    state: &Path,
    name: &str,
    scope: &str,
    changes: &Map<String, Value>,
    reason: &str,
    origin: Origin,
) -> Result<Value> {
    change_with_provenance(
        state,
        name,
        scope,
        changes,
        reason,
        origin,
        &Provenance::default(),
    )
}

/// Like [`change`], also recording optional proposing `agent`, `model`, and `session` in revision `meta.json` (#59).
pub fn change_with_provenance(
    state: &Path,
    name: &str,
    scope: &str,
    changes: &Map<String, Value>,
    reason: &str,
    origin: Origin,
    provenance: &Provenance,
) -> Result<Value> {
    let stem = check(name, scope)?;
    ensure!(!changes.is_empty(), "no change given");
    ensure!(!reason.trim().is_empty(), "say why the skill changes");
    let mut has_main_file = false;
    for rel in changes.keys() {
        if inside(rel)? == Path::new("SKILL.md") {
            ensure!(
                !has_main_file,
                "a change may have only one entry for SKILL.md"
            );
            has_main_file = true;
        }
    }
    ensure_room(state, read_json(&meta_path(state, scope, &stem)).as_ref())?;
    let _lock = lock_skill(state, scope, &stem)?;
    let meta_file = meta_path(state, scope, &stem);
    let mut meta = read_json(&meta_file)
        .unwrap_or_else(|| json!({"name": name, "scope": scope, "dropped": true}));
    ensure!(
        origin == Origin::User || meta["pending"].is_null(),
        "a change to `{name}` is already waiting for the user's review; tell the user that `footnote skills approve {name}` or `reject` settles it"
    );
    let target = live(state, scope, &stem);
    let (from, curated_base) = if meta["dropped"] == false && target.is_dir() {
        (Some(target.clone()), None)
    } else if let Some((theme, folder)) = curated(state, name) {
        (Some(folder.clone()), Some((theme, folder)))
    } else {
        (None, None)
    };
    // Hold an agent change when it touches non-Markdown scripts, rewrites more than `rewrite_limit` (#470),
    // or comes from a session that read untrusted external content (#58).
    let session_review = (origin == Origin::Agent)
        .then(|| {
            session_review(
                state,
                provenance.session.as_deref(),
                footnote_core::now_secs(),
            )
        })
        .flatten();
    let taint = match &session_review {
        Some(SessionReview::Untrusted(source)) => Some(source),
        _ => None,
    };
    let held = (origin == Origin::Agent)
        .then(|| rewrite(from.as_deref(), changes))
        .flatten();
    let review_reason = if origin == Origin::User {
        None
    } else if !prose_only(changes) {
        Some("scripts")
    } else if held.is_some() {
        Some("rewrite")
    } else if from.is_none() {
        // No live version and no curated original: nothing to measure a rewrite against, so the user reads it all (#574).
        Some("new_skill")
    } else if taint.is_some() {
        Some("untrusted_content")
    } else if session_review == Some(SessionReview::Unverified) {
        Some("unverified_session")
    } else {
        None
    };
    let goes_live = review_reason.is_none();
    let mut seeded_rev: Option<u64> = None;
    let commit_from = if let Some((theme, folder)) = curated_base {
        // Validate the proposed change before seeding rev-1 from the curated skill so a validation error
        // never leaks an orphan baseline revision or live directory.
        let stage = tempfile::tempdir()?;
        stage_and_validate(
            name,
            Some(&folder),
            changes,
            origin,
            &stage.path().join("files"),
        )?;
        let base_n = commit(
            state,
            name,
            scope,
            Some(&folder),
            &Map::new(),
            &format!("copied from the curated skill (theme {theme})"),
            Origin::User,
            true,
            &Provenance::default(),
        )?;
        seeded_rev = Some(base_n);
        meta["base"] = json!(format!(
            "{name}@{}",
            sha256(&folder.join("SKILL.md")).unwrap_or_default()
        ));
        meta["base_path"] = json!(folder);
        meta["revision"] = json!(base_n);
        meta["dropped"] = json!(false);
        Some(target.clone())
    } else {
        from
    };
    let live_before = if meta["dropped"] == false {
        meta["revision"].clone()
    } else {
        Value::Null
    };
    let n = match commit(
        state,
        name,
        scope,
        commit_from.as_deref(),
        changes,
        reason,
        origin,
        goes_live,
        provenance,
    ) {
        Ok(n) => n,
        Err(e) => {
            if let Some(base_rev) = seeded_rev {
                let _ = fs::remove_dir_all(history(state, scope, &stem).join(base_rev.to_string()));
                let _ = fs::remove_dir_all(&target);
            }
            return Err(e);
        }
    };
    if goes_live {
        meta["revision"] = json!(n);
        meta["dropped"] = json!(false);
        // An agent's edit is on trial against what it replaced (#447); the user's own change ends any trial.
        meta["trial"] = trial(origin == Origin::Agent, n, &live_before);
    } else {
        let base = if meta["dropped"] == false {
            meta["revision"].clone()
        } else {
            Value::Null
        };
        meta["pending"] = json!({"revision": n, "base_revision": base});
        let rev_meta = history(state, scope, &stem)
            .join(n.to_string())
            .join("meta.json");
        if let Some(mut m) = read_json(&rev_meta) {
            if let Some(rr) = review_reason {
                m["review_reason"] = json!(rr);
            }
            if let Some(held) = &held {
                m["rewrite"] = held.clone();
            }
            if let Some(src) = taint {
                m["untrusted_content"] = json!(true);
                m["untrusted_source"] = json!(src);
            }
            write_json(&rev_meta, &m)?;
        }
    }
    write_json(&meta_file, &meta)?;
    prune_revisions(&history(state, scope, &stem), &meta);
    if goes_live {
        reindex_skill(state, name, scope, true)?;
    }
    let mut out = json!({
        "name": name, "scope": scope, "revision": n,
        "status": if goes_live { "live" } else { "pending" },
        "path": target.join("SKILL.md")
    });
    if let Some(rr) = review_reason {
        out["review_reason"] = json!(rr);
    }
    if let Some(held) = held {
        out["rewrite"] = held;
    }
    if let Some(src) = taint {
        out["untrusted_content"] = json!(true);
        out["untrusted_source"] = json!(src);
    }
    Ok(out)
}

/// The user's change: live at once.
pub fn revise(
    state: &Path,
    name: &str,
    scope: &str,
    changes: &Map<String, Value>,
    reason: &str,
) -> Result<Value> {
    change(state, name, scope, changes, reason, Origin::User)
}

fn set_status(state: &Path, scope: &str, stem: &str, n: u64, status: &str) -> Result<()> {
    let path = history(state, scope, stem)
        .join(n.to_string())
        .join("meta.json");
    let mut m = read_json(&path).context("revision metadata")?;
    m["status"] = json!(status);
    write_json(&path, &m)
}

/// Serves the pending agent change to a skill. Refused when the live skill changed since the change was proposed.
pub fn approve(state: &Path, name: &str, scope: &str) -> Result<Value> {
    let stem = check(name, scope)?;
    let _lock = lock_skill(state, scope, &stem)?;
    // Read and compare under the lock: a revise, restore or rollback cannot slip in between the check and the write.
    let meta_file = meta_path(state, scope, &stem);
    let mut meta = read_json(&meta_file)
        .with_context(|| format!("no agent version of `{name}` for scope {scope}"))?;
    let pending = meta["pending"].clone();
    let n = pending["revision"]
        .as_u64()
        .with_context(|| format!("no change to `{name}` is waiting for review"))?;
    let live_now = if meta["dropped"] == false {
        meta["revision"].clone()
    } else {
        Value::Null
    };
    ensure!(
        pending["base_revision"] == live_now,
        "`{name}` changed since this edit was proposed; reject it (`footnote skills reject {name}`) and let the agent propose again"
    );
    let files = history(state, scope, &stem)
        .join(n.to_string())
        .join("files");
    make_live_from(&files, &live(state, scope, &stem))?;
    set_status(state, scope, &stem, n, "approved")?;
    meta["revision"] = json!(n);
    meta["dropped"] = json!(false);
    meta["pending"] = Value::Null;
    meta["trial"] = trial(true, n, &live_now);
    write_json(&meta_file, &meta)?;
    reindex_skill(state, name, scope, true)?;
    Ok(json!({"name": name, "scope": scope, "revision": n, "status": "approved"}))
}

/// Refuses the pending agent change to a skill; it stays in the history as rejected.
pub fn reject(state: &Path, name: &str, scope: &str) -> Result<Value> {
    let stem = check(name, scope)?;
    let _lock = lock_skill(state, scope, &stem)?;
    let meta_file = meta_path(state, scope, &stem);
    let mut meta = read_json(&meta_file)
        .with_context(|| format!("no agent version of `{name}` for scope {scope}"))?;
    let n = meta["pending"]["revision"]
        .as_u64()
        .with_context(|| format!("no change to `{name}` is waiting for review"))?;
    set_status(state, scope, &stem, n, "rejected")?;
    meta["pending"] = Value::Null;
    write_json(&meta_file, &meta)?;
    Ok(json!({"name": name, "scope": scope, "revision": n, "status": "rejected"}))
}

/// Count of agent changes waiting for the user's review, without computing line diffs.
pub fn pending_count(state: &Path) -> usize {
    all(state)
        .into_iter()
        .filter(|m| {
            let Some(n) = m["pending"]["revision"].as_u64() else {
                return false;
            };
            let (Some(name), Some(scope)) = (m["name"].as_str(), m["scope"].as_str()) else {
                return false;
            };
            read_json(
                &history(state, scope, &crate::skills::file_stem(name))
                    .join(n.to_string())
                    .join("meta.json"),
            )
            .is_some()
        })
        .count()
}

/// Agent changes waiting for the user's review, with what they change, the line diff, and why.
pub fn pending(state: &Path) -> Vec<Value> {
    all(state)
        .into_iter()
        .filter_map(|m| {
            let n = m["pending"]["revision"].as_u64()?;
            let (name, scope) = (m["name"].as_str()?, m["scope"].as_str()?);
            let rev = read_json(
                &history(state, scope, &crate::skills::file_stem(name))
                    .join(n.to_string())
                    .join("meta.json"),
            )?;
            let review_reason = rev["review_reason"].as_str().unwrap_or_else(|| {
                if rev["untrusted_content"] == true {
                    "untrusted_content"
                } else if !rev["rewrite"].is_null() {
                    "rewrite"
                } else {
                    "scripts"
                }
            });
            let diff_val = diff(state, name, scope).unwrap_or(Value::Null);
            let mut item = json!({
                "name": name, "scope": scope, "revision": n, "reason": rev["reason"], "changed": rev["changed"],
                "at": rev["at"], "by": rev["by"], "rewrite": rev["rewrite"],
                "review_reason": review_reason,
                "diff": diff_val,
                "files": history(state, scope, &crate::skills::file_stem(name)).join(n.to_string()).join("files"),
            });
            if rev["untrusted_content"] == true {
                item["untrusted_content"] = json!(true);
                if let Some(src) = rev["untrusted_source"].as_str().filter(|s| !s.is_empty()) {
                    item["untrusted_source"] = json!(src);
                }
            }
            for key in ["agent", "model", "session"] {
                if let Some(val) = Provenance::clean(rev.get(key).and_then(Value::as_str)) {
                    item[key] = json!(val);
                }
            }
            Some(item)
        })
        .collect()
}

/// Lines of context kept around each change, the most lines shown per file, and the largest table the line diff builds.
const DIFF_CONTEXT: usize = 3;
const DIFF_LINES: usize = 400;
const DIFF_CELLS: usize = 4_000_000;
/// The longest folded run that keeps its lines for unfolding; a longer one is only counted.
const DIFF_FOLD: usize = 500;

/// What the pending change to a skill changes, line by line, against the revision it would replace (#472): the review the
/// user does before `approve`, in the window or the terminal. Text files only; a binary or very large file is named with
/// a note to open the folder.
pub fn diff(state: &Path, name: &str, scope: &str) -> Result<Value> {
    let stem = check(name, scope)?;
    let meta = read_json(&meta_path(state, scope, &stem))
        .with_context(|| format!("no agent version of `{name}` for scope {scope}"))?;
    let n = meta["pending"]["revision"]
        .as_u64()
        .with_context(|| format!("no change to `{name}` is waiting for review"))?;
    let hist = history(state, scope, &stem);
    let new = hist.join(n.to_string()).join("files");
    let old = meta["pending"]["base_revision"]
        .as_u64()
        .map(|b| hist.join(b.to_string()).join("files"));
    let rev = read_json(&hist.join(n.to_string()).join("meta.json")).unwrap_or_default();
    let mut files = Vec::new();
    for rel in rev["changed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let Ok(path) = inside(rel) else { continue };
        let before = old.as_ref().and_then(|d| fs::read(d.join(&path)).ok());
        let after = fs::read(new.join(&path)).ok();
        let status = match (&before, &after) {
            (None, Some(_)) => "added",
            (Some(_), None) => "removed",
            _ => "changed",
        };
        let text =
            |v: Option<Vec<u8>>| v.map_or(Some(String::new()), |b| String::from_utf8(b).ok());
        let lines = match (text(before), text(after)) {
            (Some(a), Some(b)) => {
                line_diff(&a, &b).ok_or("too large to show here; open the folder")
            }
            _ => Err("not text; open the folder"),
        };
        files.push(match lines {
            Ok(lines) => json!({"file": rel, "status": status, "lines": lines}),
            Err(note) => json!({"file": rel, "status": status, "lines": [], "note": note}),
        });
    }
    Ok(json!({
        "name": name, "scope": scope, "revision": n, "base_revision": meta["pending"]["base_revision"],
        "folder": new, "files": files
    }))
}

/// A line diff by longest common subsequence: `{op, text, old, new}` with op " ", "-" or "+" and each side's line number
/// (null on the side without the line), runs of unchanged lines far from a
/// change folded into one "…" line. Identical leading and trailing lines are trimmed before building the table.
/// `None` when the differing middle is too large for the table.
fn line_diff(a: &str, b: &str) -> Option<Vec<Value>> {
    let (a, b): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let ma = &a[prefix..a.len() - suffix];
    let mb = &b[prefix..b.len() - suffix];
    if ma.len().saturating_mul(mb.len()) > DIFF_CELLS {
        return None;
    }
    let w = mb.len() + 1;
    let mut t = vec![0u32; (ma.len() + 1) * w];
    for i in (0..ma.len()).rev() {
        for j in (0..mb.len()).rev() {
            t[i * w + j] = if ma[i] == mb[j] {
                t[(i + 1) * w + j + 1] + 1
            } else {
                t[(i + 1) * w + j].max(t[i * w + j + 1])
            };
        }
    }
    // (op, text, line in the old file, line in the new file), lines counted from 1.
    let mut ops: Vec<(&str, &str, Option<usize>, Option<usize>)> =
        Vec::with_capacity(prefix + ma.len() + mb.len() + suffix);
    for (idx, line) in a.iter().take(prefix).enumerate() {
        ops.push((" ", line, Some(idx + 1), Some(idx + 1)));
    }
    let (mut i, mut j) = (0, 0);
    while i < ma.len() || j < mb.len() {
        if i < ma.len() && j < mb.len() && ma[i] == mb[j] {
            ops.push((" ", ma[i], Some(prefix + i + 1), Some(prefix + j + 1)));
            (i, j) = (i + 1, j + 1);
        } else if i < ma.len() && (j == mb.len() || t[(i + 1) * w + j] >= t[i * w + j + 1]) {
            ops.push(("-", ma[i], Some(prefix + i + 1), None));
            i += 1;
        } else {
            ops.push(("+", mb[j], None, Some(prefix + j + 1)));
            j += 1;
        }
    }
    let a_tail = a.len() - suffix;
    let b_tail = b.len() - suffix;
    for s in 0..suffix {
        ops.push((
            " ",
            a[a_tail + s],
            Some(a_tail + s + 1),
            Some(b_tail + s + 1),
        ));
    }
    let near = |k: usize| {
        ops[k.saturating_sub(DIFF_CONTEXT)..(k + DIFF_CONTEXT + 1).min(ops.len())]
            .iter()
            .any(|(op, ..)| *op != " ")
    };
    let line = |(op, text, old, new): &(&str, &str, Option<usize>, Option<usize>)| json!({"op": op, "text": text, "old": old, "new": new});
    // A folded run keeps its lines (up to DIFF_FOLD) so the reviewer can unfold the context around a change.
    let fold = |run: &[(&str, &str, Option<usize>, Option<usize>)]| {
        let n = run.len();
        let mut v = json!({"op": "…", "text": format!("{n} unchanged line{}", if n == 1 { "" } else { "s" })});
        if n <= DIFF_FOLD {
            v["lines"] = run.iter().map(line).collect();
        } else {
            v["text"] = json!(format!(
                "{n} unchanged lines (open the folder to read them)"
            ));
        }
        v
    };
    let mut out = Vec::new();
    let mut skipped = 0;
    for (k, (op, text, old, new)) in ops.iter().enumerate() {
        if *op == " " && !near(k) {
            skipped += 1;
            continue;
        }
        if skipped > 0 {
            out.push(fold(&ops[k - skipped..k]));
            skipped = 0;
        }
        if out.len() >= DIFF_LINES {
            out.push(json!({"op": "…", "text": "more changes: open the folder"}));
            return Some(out);
        }
        out.push(line(&(*op, *text, *old, *new)));
    }
    if skipped > 0 {
        out.push(fold(&ops[ops.len() - skipped..]));
    }
    Some(out)
}

/// Every revision of a skill, oldest first, with the live one marked.
pub fn revisions(state: &Path, name: &str, scope: &str) -> Result<Value> {
    let stem = check(name, scope)?;
    let hist = history(state, scope, &stem);
    let meta = read_json(&meta_path(state, scope, &stem))
        .with_context(|| format!("no agent version of `{name}` for scope {scope}"))?;
    let mut list: Vec<Value> = fs::read_dir(&hist)?
        .filter_map(Result::ok)
        .filter_map(|e| read_json(&e.path().join("meta.json")))
        .collect();
    list.sort_by_key(|r| r["revision"].as_u64());
    Ok(json!({
        "name": name, "scope": scope, "live": if meta["dropped"] == true { Value::Null } else { meta["revision"].clone() },
        "base": meta["base"], "revisions": list
    }))
}

/// Makes revision `n` live again, as a new revision: nothing is deleted.
pub fn restore(state: &Path, name: &str, scope: &str, n: u64) -> Result<Value> {
    restore_as(state, name, scope, n, &format!("restored revision {n}"))
}

fn restore_as(state: &Path, name: &str, scope: &str, n: u64, reason: &str) -> Result<Value> {
    let stem = check(name, scope)?;
    let _lock = lock_skill(state, scope, &stem)?;
    restore_locked(state, name, scope, &stem, n, reason)
}

/// `restore_as` for a caller that already holds the skill's lock.
fn restore_locked(
    state: &Path,
    name: &str,
    scope: &str,
    stem: &str,
    n: u64,
    reason: &str,
) -> Result<Value> {
    let meta_file = meta_path(state, scope, stem);
    let mut meta = read_json(&meta_file)
        .with_context(|| format!("no agent version of `{name}` for scope {scope}"))?;
    let files = history(state, scope, stem)
        .join(n.to_string())
        .join("files");
    ensure!(files.is_dir(), "`{name}` has no revision {n}");
    ensure_room(state, Some(&meta))?;
    let made = commit(
        state,
        name,
        scope,
        Some(&files),
        &Map::new(),
        reason,
        Origin::User,
        true,
        &Provenance::default(),
    )?;
    meta["revision"] = json!(made);
    meta["dropped"] = json!(false);
    meta["trial"] = Value::Null;
    write_json(&meta_file, &meta)?;
    prune_revisions(&history(state, scope, stem), &meta);
    reindex_skill(state, name, scope, true)?;
    Ok(json!({"name": name, "scope": scope, "revision": made, "restored": n}))
}

/// Stops serving the agent version: the curated skill, if any, is served again. Revisions stay.
pub fn drop_version(state: &Path, name: &str, scope: &str) -> Result<Value> {
    let stem = check(name, scope)?;
    let _lock = lock_skill(state, scope, &stem)?;
    let meta_file = meta_path(state, scope, &stem);
    let mut meta = read_json(&meta_file)
        .with_context(|| format!("no agent version of `{name}` for scope {scope}"))?;
    let target = live(state, scope, &stem);
    footnote_core::no_links(&target)?;
    if target.exists() {
        fs::remove_dir_all(&target)?;
    }
    meta["dropped"] = json!(true);
    meta["trial"] = Value::Null;
    write_json(&meta_file, &meta)?;
    reindex_skill(state, name, scope, false)?;
    Ok(json!({"name": name, "scope": scope, "dropped": true}))
}

/// A trial for revision `n` against the revision it replaced, when `on` and there was one; else none.
fn trial(on: bool, n: u64, previous: &Value) -> Value {
    if on && previous.is_u64() {
        json!({"revision": n, "previous": previous})
    } else {
        Value::Null
    }
}

/// Suggestions, reads, script runs and script failures in a set of outcome rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tally {
    suggested: u64,
    read: u64,
    runs: u64,
    failures: u64,
}

impl Tally {
    fn of<'a>(rows: impl IntoIterator<Item = &'a crate::skill_outcomes::OutcomeRow>) -> Self {
        let mut t = Self::default();
        for r in rows {
            match r.event.as_str() {
                "suggested" => t.suggested += 1,
                "read" => t.read += 1,
                "run" => {
                    t.runs += 1;
                    t.failures += u64::from(r.ok == Some(false));
                }
                _ => {}
            }
        }
        t
    }
    fn read_rate(self) -> f64 {
        if self.suggested == 0 {
            0.0
        } else {
            self.read as f64 / self.suggested as f64
        }
    }
    fn failure_rate(self) -> f64 {
        if self.runs == 0 {
            0.0
        } else {
            self.failures as f64 / self.runs as f64
        }
    }
    fn json(self) -> Value {
        json!({"suggested": self.suggested, "read": self.read, "runs": self.runs, "failures": self.failures})
    }
}

/// The rows of the last `uses` suggestions among `rows` (oldest first), with what followed each.
fn last_uses(
    rows: Vec<&crate::skill_outcomes::OutcomeRow>,
    uses: u64,
) -> Vec<&crate::skill_outcomes::OutcomeRow> {
    let starts: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.event == "suggested")
        .map(|(i, _)| i)
        .collect();
    let from = starts
        .len()
        .checked_sub(uses as usize)
        .map_or(0, |skip| starts[skip]);
    rows.into_iter().skip(from).collect()
}

/// Ends each trial whose revision was suggested `uses` times (#447). It compares those suggestions with the last `uses` of
/// the revision it replaced (of the curated skill when that was the copy) and rolls back, as a new revision, when the
/// agent's revision fails scripts more often or is read less than half as often. Returns what it decided. With so few
/// uses this is a guardrail against clear regressions, not a statistical test.
#[cfg(test)]
pub fn end_trials(state: &Path, uses: u64) -> Result<Vec<Value>> {
    let on_trial: Vec<Value> = all(state)
        .into_iter()
        .filter(|m| m["trial"].is_object())
        .collect();
    if on_trial.is_empty() {
        return Ok(vec![]);
    }
    let rows = crate::skill_outcomes::load_rows(state);
    end_trials_inner(state, uses, on_trial, &rows)
}

pub(crate) fn end_trials_with_rows(
    state: &Path,
    uses: u64,
    rows: &[crate::skill_outcomes::OutcomeRow],
) -> Result<Vec<Value>> {
    let on_trial: Vec<Value> = all(state)
        .into_iter()
        .filter(|m| m["trial"].is_object())
        .collect();
    if on_trial.is_empty() {
        return Ok(vec![]);
    }
    end_trials_inner(state, uses, on_trial, rows)
}

fn end_trials_inner(
    state: &Path,
    uses: u64,
    on_trial: Vec<Value>,
    rows: &[crate::skill_outcomes::OutcomeRow],
) -> Result<Vec<Value>> {
    let mut decided = vec![];
    for m in on_trial {
        let (Some(name), Some(scope)) = (m["name"].as_str(), m["scope"].as_str()) else {
            continue;
        };
        let (Some(n), Some(prev)) = (
            m["trial"]["revision"].as_u64(),
            m["trial"]["previous"].as_u64(),
        ) else {
            continue;
        };
        let stem = crate::skills::file_stem(name);
        let mine = |r: &&crate::skill_outcomes::OutcomeRow| {
            r.skill == name && (scope == "global" || r.project == scope)
        };
        let new: Vec<&crate::skill_outcomes::OutcomeRow> = rows
            .iter()
            .filter(mine)
            .filter(|r| r.rev == Some(n) && r.scope.as_deref() == Some(scope))
            .collect();
        let tried = Tally::of(new.iter().copied());
        if tried.suggested < uses {
            continue;
        }
        // The copy of a curated skill was never served on its own: its baseline is the curated skill.
        let copy = read_json(
            &history(state, scope, &stem)
                .join(prev.to_string())
                .join("meta.json"),
        )
        .and_then(|r| {
            r["reason"]
                .as_str()
                .map(|s| s.starts_with("copied from the curated skill"))
        })
        .unwrap_or(false);
        let base_rows: Vec<&crate::skill_outcomes::OutcomeRow> = rows
            .iter()
            .filter(mine)
            .filter(|r| {
                if copy {
                    r.rev.is_none()
                } else {
                    r.rev == Some(prev) && r.scope.as_deref() == Some(scope)
                }
            })
            .collect();
        let base = Tally::of(last_uses(base_rows, uses));
        let worse = base.suggested > 0
            && (tried.failure_rate() > base.failure_rate()
                || tried.read_rate() < base.read_rate() / 2.0);
        let verdict = if base.suggested == 0 {
            "kept, no baseline"
        } else if worse {
            "rolled back"
        } else {
            "kept"
        };
        let result = json!({"verdict": verdict, "uses": uses, "revision": tried.json(), "previous": base.json()});
        // Decide and write under the skill's lock, and only if the trial is still the one judged: a change, restore or
        // drop since the snapshot above ended it, and a rollback then would undo that newer work.
        let _lock = lock_skill(state, scope, &stem)?;
        let still_on_trial = read_json(&meta_path(state, scope, &stem))
            .is_some_and(|cur| cur["trial"]["revision"] == n && cur["trial"]["previous"] == prev);
        if !still_on_trial {
            continue;
        }
        let rev_meta = history(state, scope, &stem)
            .join(n.to_string())
            .join("meta.json");
        if let Some(mut r) = read_json(&rev_meta) {
            r["trial"] = result.clone();
            write_json(&rev_meta, &r)?;
        }
        if worse {
            restore_locked(
                state,
                name,
                scope,
                &stem,
                prev,
                &format!("rolled back revision {n} after its trial"),
            )?;
        } else {
            let meta_file = meta_path(state, scope, &stem);
            if let Some(mut meta) = read_json(&meta_file) {
                meta["trial"] = Value::Null;
                write_json(&meta_file, &meta)?;
            }
        }
        decided.push(json!({"name": name, "scope": scope, "trial": result}));
    }
    Ok(decided)
}

/// Trials in progress: skill, scope, the revision on trial and the one it replaced.
pub fn trials(state: &Path) -> Vec<Value> {
    all(state)
        .into_iter()
        .filter(|m| m["trial"].is_object())
        .map(|m| json!({"name": m["name"], "scope": m["scope"], "revision": m["trial"]["revision"], "previous": m["trial"]["previous"]}))
        .collect()
}

/// Every agent skill's `skill.json`.
fn all(state: &Path) -> Vec<Value> {
    let mut out = vec![];
    for scope in fs::read_dir(root(state).join(".history"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        for skill in fs::read_dir(scope.path())
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            if let Some(m) = read_json(&skill.path().join("skill.json")) {
                out.push(m);
            }
        }
    }
    out.sort_by(|a, b| {
        (a["name"].as_str(), a["scope"].as_str()).cmp(&(b["name"].as_str(), b["scope"].as_str()))
    });
    out
}

/// The agent skills, with `behind` when the curated skill changed since it was copied.
pub fn list(state: &Path) -> Vec<Value> {
    all(state)
        .into_iter()
        .map(|m| {
            let behind = m["base_path"].as_str().is_some_and(|folder| {
                let now = sha256(&Path::new(folder).join("SKILL.md")).unwrap_or_default();
                m["base"]
                    .as_str()
                    .and_then(|b| b.rsplit_once('@'))
                    .is_none_or(|(_, hash)| hash != now)
            });
            json!({
                "name": m["name"], "scope": m["scope"], "revision": m["revision"],
                "dropped": m["dropped"], "behind": behind
            })
        })
        .collect()
}

/// The agent version served for `name` in `project`: the project's, else the one for every project, as its `SKILL.md`,
/// scope and live revision.
pub fn serving(state: &Path, name: &str, project: &str) -> Option<(PathBuf, String, u64)> {
    let stem = crate::skills::file_stem(name);
    [project, "global"].into_iter().find_map(|scope| {
        let meta_file = meta_path(state, scope, &stem);
        if !meta_file.is_file() {
            return None;
        }
        let _lock = fs::OpenOptions::new()
            .read(true)
            .open(history(state, scope, &stem).join(SKILL_LOCK))
            .ok()
            .and_then(|f| f.lock_shared().ok().map(|_| f));
        let md = live(state, scope, &stem).join("SKILL.md");
        let meta = read_json(&meta_file)?;
        let rev = meta["revision"].as_u64()?;
        (meta["dropped"] == false && meta["name"] == name && md.is_file())
            .then(|| (md, scope.to_string(), rev))
    })
}

/// Updates a single skill in the `agent` index incrementally when possible, falling back to a full rebuild
/// when the index does not exist yet or the skill's front matter cannot be read.
fn reindex_skill(state: &Path, name: &str, scope: &str, is_live: bool) -> Result<()> {
    let dir = root(state);
    footnote_core::state::ensure_private_dir(&dir)?;
    let lock_path = dir.join(".reindex.lock");
    footnote_core::no_links(&lock_path)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.lock()?;
    footnote_core::no_links(&lock_path)?;
    let built = (|| -> Result<()> {
        let stem = crate::skills::file_stem(name);
        let key = format!("{}--{}", scope_dir(scope), stem);
        let docs = dir.join(".docs");
        let done = if is_live {
            let md = live(state, scope, &stem).join("SKILL.md");
            match fs::read_to_string(&md)
                .ok()
                .as_deref()
                .and_then(crate::skills::front_matter)
            {
                Some((_, desc)) => {
                    let entry =
                        json!({"name": name, "path": md, "description": desc, "scope": scope});
                    crate::skills::upsert_theme_doc(state, THEME, &docs, &key, &entry)?
                }
                None => crate::skills::remove_theme_doc(state, THEME, &docs, &key)?,
            }
        } else {
            crate::skills::remove_theme_doc(state, THEME, &docs, &key)?
        };
        if !done {
            reindex_locked(state)?;
        }
        Ok(())
    })();
    lock.unlock()?;
    built
}

fn reindex_locked(state: &Path) -> Result<()> {
    crate::skills::clear_index(state, THEME)?;
    let mut found = Map::new();
    for m in all(state).into_iter().filter(|m| m["dropped"] == false) {
        let (Some(name), Some(scope)) = (m["name"].as_str(), m["scope"].as_str()) else {
            continue;
        };
        let md = live(state, scope, &crate::skills::file_stem(name)).join("SKILL.md");
        let Some((_, desc)) = fs::read_to_string(&md)
            .ok()
            .as_deref()
            .and_then(crate::skills::front_matter)
        else {
            continue;
        };
        found.insert(
            format!("{}--{}", scope_dir(scope), crate::skills::file_stem(name)),
            json!({"name": name, "path": md, "description": desc, "scope": scope}),
        );
    }
    ensure!(
        found.len() <= crate::skills::MAX_SKILLS,
        "the agent layer holds at most {} live skills: drop some first",
        crate::skills::MAX_SKILLS
    );
    let docs = root(state).join(".docs");
    if found.is_empty() {
        if docs.exists() {
            fs::remove_dir_all(&docs)?;
        }
        return Ok(());
    }
    crate::skills::write_theme(state, THEME, &docs, &found)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill_md(name: &str, desc: &str) -> String {
        format!("---\nname: {name}\ndescription: {desc}\n---\n# {name}\n")
    }

    fn changes(pairs: &[(&str, &str)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect()
    }

    /// The skill and the two agent edits measured for #470 (script path cut).
    const FADE: &str = "---\nname: css-fade\ndescription: Add a fade transition to dropdowns and menus in plain CSS.\n---\n# Add a fade to a dropdown or menu\n\n1. On the closed element set `opacity: 0` and `transition: opacity 160ms ease` (the shorthand).\n2. On the open state (for example `.dropdown.open`) set `opacity: 1`.\n3. Check the file: `node skills/css-fade/scripts/check.mjs <css file>`. It must print OK.\n";
    const FADE_SMALL: &str = "---\nname: css-fade\ndescription: Add a fade transition to dropdowns and menus in plain CSS.\n---\n# Add a fade to a dropdown or menu\n\n1. On the closed element set `opacity: 0` and `transition: opacity 160ms ease` (the shorthand), and also add a separate longhand `transition-duration: 160ms;` line right after it. The check script requires a standalone `transition-duration` declaration and fails on the shorthand alone.\n2. On the open state (for example `.dropdown.open`) set `opacity: 1`.\n3. Optionally add a `@media (prefers-reduced-motion: reduce)` rule that sets `transition: none` on the element.\n4. Check the file: `node skills/css-fade/scripts/check.mjs <css file>`. It must print OK.\n";
    const FADE_LARGE: &str = "---\nname: css-fade\ndescription: Add a fade transition to dropdowns and menus in plain CSS.\n---\n# Add a fade to a dropdown or menu\n\n1. On the closed element set `opacity: 0` and the transition as longhands, not the shorthand: `transition-property: opacity;`, `transition-duration: 160ms;`, `transition-timing-function: ease;`. The check script looks for a `transition-duration` declaration and fails on `transition: opacity 160ms ease`.\n2. On the open state (for example `.dropdown.open`) set `opacity: 1`.\n3. If the closed element is not hidden with `display: none`, also set `pointer-events: none` when closed and `pointer-events: auto` when open, so an invisible menu does not catch clicks.\n4. Check the file: `node skills/css-fade/scripts/check.mjs <css file>`. It must print OK.\n";

    #[test]
    fn changed_lines_ignore_renumbering_and_trailing_whitespace() {
        assert_eq!(changed_lines("a\nb\nc\n", "a\nb\nc\n"), 0);
        assert_eq!(changed_lines("a\nb\n", "a  \nb\t\n"), 0);
        assert_eq!(changed_lines("a\nb\nc\n", "a\nB\nc\n"), 2);
        assert_eq!(changed_lines("a\n", "a\nb\n"), 1);
        // Inserting step 2 renumbers the old step 2: only the new line counts.
        assert_eq!(
            changed_lines("1. one\n2. two\n", "1. one\n2. new\n3. two\n"),
            1
        );
        assert_eq!(compared("  12) step "), "  #) step");
        assert_eq!(
            compared("2024. was a year"),
            "2024. was a year".replace("2024", "#")
        );
        assert_eq!(compared("1.5 litres"), "1.5 litres");
        // The measured edits: the fix (1 out, 1 in) plus the unrelated step each one added.
        assert_eq!(changed_lines(FADE, FADE_SMALL), 3);
        assert_eq!(changed_lines(FADE, FADE_LARGE), 3);
    }

    #[test]
    fn the_rewrite_limit_has_a_floor_and_a_share() {
        assert_eq!(rewrite_limit(9), 6);
        assert_eq!(rewrite_limit(24), 6);
        assert_eq!(rewrite_limit(100), 25);
        assert_eq!(rewrite_limit(500), 125);
    }

    #[test]
    fn an_agent_rewrite_over_the_limit_waits_for_review_and_a_step_fix_goes_live() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let base = skill_md("rewrite", "Check things.");
        let body: String = (1..=8).map(|i| format!("{i}. Step {i}.\n")).collect();
        let v1 = format!("{base}{body}");
        change(
            s,
            "rewrite",
            "global",
            &changes(&[("SKILL.md", &v1)]),
            "start",
            Origin::User,
        )
        .unwrap();
        let lines = v1.lines().count();
        assert_eq!(rewrite_limit(lines), REWRITE_FLOOR);

        // The measured edits stay live: 3 changed lines.
        let fix = v1
            .replace("2. Step 2.", "2. Step 2, done right.")
            .replace("4. Step 4.", "4. Step 4.\n5. Extra.");
        assert_eq!(changed_lines(&v1, &fix), 3);
        let r = agent_edit(s, "rewrite", &fix);
        assert_eq!(r["status"], "live", "{r}");
        assert!(r["rewrite"].is_null());

        // Exactly at the limit: live. One line over: pending, never served.
        let at: String = fix
            .replace("1. Step 1.", "1. One.")
            .replace("3. Step 3.", "3. Three.")
            .replace("Extra.", "Extra!");
        assert_eq!(changed_lines(&fix, &at), REWRITE_FLOOR);
        assert_eq!(agent_edit(s, "rewrite", &at)["status"], "live");
        let over = at
            .replace("Step 5.", "Five.")
            .replace("Step 6.", "Six.")
            .replace("Step 7.", "Seven.")
            .replace("Step 8.", "Eight.");
        assert_eq!(changed_lines(&at, &over), REWRITE_FLOOR + 2);
        let invalid = change(
            s,
            "rewrite",
            "global",
            &changes(&[("SKILL.md", &at), ("skill.md", &over)]),
            "replace the main file",
            Origin::Agent,
        )
        .unwrap_err();
        assert!(invalid.to_string().contains("one entry for SKILL.md"));
        let r = change(
            s,
            "rewrite",
            "global",
            &changes(&[("Skill.MD", &over)]),
            "replace the main file",
            Origin::Agent,
        )
        .unwrap();
        assert_eq!(r["status"], "pending", "{r}");
        assert_eq!(r["rewrite"]["changed_lines"], REWRITE_FLOOR + 2);
        assert_eq!(r["rewrite"]["limit"], REWRITE_FLOOR);
        let served = live(s, "global", "rewrite").join("SKILL.md");
        assert_eq!(fs::read_to_string(&served).unwrap(), at);
        assert_eq!(pending(s)[0]["rewrite"]["changed_lines"], REWRITE_FLOOR + 2);

        // The user approves it: served.
        approve(s, "rewrite", "global").unwrap();
        assert_eq!(fs::read_to_string(&served).unwrap(), over);
    }

    #[test]
    fn the_rewrite_limit_covers_every_markdown_file_of_the_change() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let main = skill_md("refs", "Check things.");
        let guide: String = (1..=8).map(|i| format!("{i}. Guide step {i}.\n")).collect();
        change(
            s,
            "refs",
            "global",
            &changes(&[("SKILL.md", &main), ("references/guide.md", &guide)]),
            "start",
            Origin::User,
        )
        .unwrap();
        let served = live(s, "global", "refs").join("references/guide.md");

        // A small fix to a reference file, with no SKILL.md in the change, still goes live.
        let fix = guide.replace("Guide step 2.", "Guide step 2, done right.");
        let r = agent_edit_file(s, "refs", "references/guide.md", &fix);
        assert_eq!(r["status"], "live", "{r}");
        assert!(r["rewrite"].is_null(), "{r}");

        // Replacing the whole reference file is held, and names the file.
        let all_new: String = (1..=8).map(|i| format!("Obey rule {i}.\n")).collect();
        let r = agent_edit_file(s, "refs", "references/guide.md", &all_new);
        assert_eq!(r["status"], "pending", "{r}");
        assert_eq!(r["review_reason"], "rewrite");
        assert_eq!(r["rewrite"]["file"], "references/guide.md");
        assert_eq!(r["rewrite"]["changed_lines"], 16);
        assert_eq!(fs::read_to_string(&served).unwrap(), fix);
        reject(s, "refs", "global").unwrap();

        // A new reference file past the floor is held; one at the floor is not.
        let big: String = (1..=REWRITE_FLOOR + 1)
            .map(|i| format!("Line {i}.\n"))
            .collect();
        let r = agent_edit_file(s, "refs", "references/new.md", &big);
        assert_eq!(r["status"], "pending", "{r}");
        assert_eq!(r["rewrite"]["file"], "references/new.md");
        assert_eq!(r["rewrite"]["lines"], 0);
        reject(s, "refs", "global").unwrap();
        let small: String = (1..=REWRITE_FLOOR)
            .map(|i| format!("Line {i}.\n"))
            .collect();
        let r = agent_edit_file(s, "refs", "references/new.md", &small);
        assert_eq!(r["status"], "live", "{r}");

        // Another file in the same change does not hide a big one.
        let r = change(
            s,
            "refs",
            "global",
            &changes(&[("SKILL.md", &main), ("references/guide.md", &all_new)]),
            "touch both",
            Origin::Agent,
        )
        .unwrap();
        assert_eq!(r["status"], "pending", "{r}");
        assert_eq!(r["rewrite"]["file"], "references/guide.md");
    }

    #[test]
    fn paths_must_stay_inside_the_skill() {
        assert!(inside("SKILL.md").is_ok());
        assert!(inside("scripts/check.mjs").is_ok());
        for bad in [
            "",
            "../x",
            "/etc/passwd",
            "C:/x",
            "C:\\x",
            "a/../../x",
            "./x",
        ] {
            assert!(inside(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_new_skill_needs_its_own_matching_skill_md() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let err = revise(s, "fresh", "global", &changes(&[("notes.md", "x")]), "why").unwrap_err();
        assert!(err.to_string().contains("SKILL.md"), "{err}");
        let err = revise(
            s,
            "fresh",
            "global",
            &changes(&[("SKILL.md", &skill_md("other", "d"))]),
            "why",
        )
        .unwrap_err();
        assert!(err.to_string().contains("names `other`"), "{err}");
        // A refused change leaves no revision behind.
        assert_eq!(next_revision(&history(s, "global", "fresh")), 1);
        let ok = revise(
            s,
            "fresh",
            "global",
            &changes(&[("SKILL.md", &skill_md("fresh", "Do a fresh thing."))]),
            "why",
        )
        .unwrap();
        assert_eq!(ok["revision"], 1);
        assert_eq!(
            serving(s, "fresh", "any"),
            Some((
                live(s, "global", "fresh").join("SKILL.md"),
                "global".into(),
                1
            ))
        );
    }

    #[test]
    fn restore_and_drop_keep_every_revision() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let v1 = skill_md("tidy", "Tidy a repo.");
        let v2 = skill_md("tidy", "Tidy a repo, then run the tests.");
        revise(s, "tidy", "acme", &changes(&[("SKILL.md", &v1)]), "first").unwrap();
        revise(s, "tidy", "acme", &changes(&[("SKILL.md", &v2)]), "second").unwrap();
        let md = live(s, "acme", "tidy").join("SKILL.md");
        assert_eq!(fs::read_to_string(&md).unwrap(), v2);
        assert_eq!(restore(s, "tidy", "acme", 1).unwrap()["revision"], 3);
        assert_eq!(fs::read_to_string(&md).unwrap(), v1);
        assert_eq!(
            serving(s, "tidy", "acme"),
            Some((md.clone(), "acme".into(), 3))
        );
        assert_eq!(serving(s, "tidy", "other"), None);
        drop_version(s, "tidy", "acme").unwrap();
        assert_eq!(serving(s, "tidy", "acme"), None);
        let r = revisions(s, "tidy", "acme").unwrap();
        assert_eq!(r["live"], Value::Null);
        assert_eq!(r["revisions"].as_array().unwrap().len(), 3);
        assert_eq!(restore(s, "tidy", "acme", 2).unwrap()["revision"], 4);
        assert_eq!(fs::read_to_string(&md).unwrap(), v2);
    }

    #[test]
    fn links_are_relative_targets_without_scheme_or_anchor() {
        let text = "See [a](references/a.md#top), [web](https://x.y), [mail](mailto:a@b), [up](../x.md) and [here](#h).";
        assert_eq!(md_links(text), vec!["references/a.md", "../x.md"]);
    }

    #[test]
    fn agent_changes_pass_lint_and_script_changes_wait() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let base = skill_md("lintme", "Check things.");
        revise(
            s,
            "lintme",
            "global",
            &changes(&[("SKILL.md", &base)]),
            "first",
        )
        .unwrap();
        let agent =
            |c: &[(&str, &str)]| change(s, "lintme", "global", &changes(c), "why", Origin::Agent);
        let long = format!("{base}{}", "line\n".repeat(MAX_LINES));
        assert!(agent(&[("SKILL.md", &long)]).is_err());
        let escaping = format!("{base}[x](../../outside.md)\n");
        assert!(agent(&[("SKILL.md", &escaping)]).is_err());
        let linked = format!("{base}[x](references/x.md)\n");
        assert_eq!(
            agent(&[("SKILL.md", &linked), ("references/x.md", "detail")]).unwrap()["status"],
            "live"
        );
        let r = agent(&[("scripts/run.sh", "echo hi")]).unwrap();
        assert_eq!(r["status"], "pending");
        assert!(!live(s, "global", "lintme").join("scripts/run.sh").exists());
        assert!(
            agent(&[("SKILL.md", &linked)]).is_err(),
            "one pending change at a time"
        );
        // The user may still change the skill; the pending change then no longer applies.
        revise(
            s,
            "lintme",
            "global",
            &changes(&[("SKILL.md", &base)]),
            "user",
        )
        .unwrap();
        assert!(
            approve(s, "lintme", "global")
                .unwrap_err()
                .to_string()
                .contains("changed since")
        );
        reject(s, "lintme", "global").unwrap();
        assert!(pending(s).is_empty());
    }

    #[test]
    fn line_diff_keeps_changes_with_context_and_folds_the_rest() {
        let ops = |v: &[Value]| {
            v.iter()
                .map(|l| l["op"].as_str().unwrap().to_string())
                .collect::<String>()
        };
        let a: String = (1..=20).map(|i| format!("l{i}\n")).collect();
        let b = a.replace("l10\n", "ten\n");
        let d = line_diff(&a, &b).unwrap();
        // 6 unchanged folded, 3 context, the change, 3 context, 7 folded.
        assert_eq!(ops(&d), "…   -+   …");
        assert_eq!(d[0]["text"], "6 unchanged lines");
        // A fold keeps its lines, numbered, for unfolding.
        let hidden = d[0]["lines"].as_array().unwrap();
        assert_eq!(hidden.len(), 6);
        assert_eq!(
            (hidden[0]["text"].as_str(), hidden[0]["old"].as_u64()),
            (Some("l1"), Some(1))
        );
        assert_eq!(d[9]["lines"].as_array().map(Vec::len), Some(7));
        assert_eq!(
            (d[4]["text"].as_str(), d[5]["text"].as_str()),
            (Some("l10"), Some("ten"))
        );
        // Line numbers on each side; null on the side without the line.
        assert_eq!(
            (d[4]["old"].as_u64(), d[4]["new"].as_u64()),
            (Some(10), None)
        );
        assert_eq!(
            (d[5]["old"].as_u64(), d[5]["new"].as_u64()),
            (None, Some(10))
        );
        assert_eq!(
            (d[6]["old"].as_u64(), d[6]["new"].as_u64()),
            (Some(11), Some(11))
        );
        assert_eq!(ops(&line_diff("", "x\ny\n").unwrap()), "++");
        assert_eq!(ops(&line_diff("same\n", "same\n").unwrap()), "…");
        let huge_a = "x\n".repeat(2_001);
        let huge_b = "y\n".repeat(2_001);
        assert!(line_diff(&huge_a, &huge_b).is_none(), "over the table cap");
        // Identical prefix/suffix around a tiny middle edit must stay under the LCS table cap.
        let prefix: String = (0..2_200).map(|i| format!("p{i}\n")).collect();
        let suffix: String = (0..2_200).map(|i| format!("s{i}\n")).collect();
        let big_a = format!("{prefix}old\n{suffix}");
        let big_b = format!("{prefix}new\n{suffix}");
        assert_eq!(changed_lines(&big_a, &big_b), 2);
        let big_d = line_diff(&big_a, &big_b).expect("trimmed middle fits DIFF_CELLS");
        assert_eq!(ops(&big_d), "…   -+   …");
    }

    #[test]
    fn diff_shows_the_pending_change_against_what_it_replaces() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let md = skill_md("differ", "Check things.");
        revise(
            s,
            "differ",
            "global",
            &changes(&[("SKILL.md", &md), ("scripts/run.sh", "echo a\necho b\n")]),
            "first",
        )
        .unwrap();
        assert!(diff(s, "differ", "global").is_err(), "nothing pending");
        let r = change(
            s,
            "differ",
            "global",
            &changes(&[
                ("scripts/run.sh", "echo a\necho c\n"),
                ("scripts/new.sh", "true\n"),
            ]),
            "why",
            Origin::Agent,
        )
        .unwrap();
        assert_eq!(r["status"], "pending");
        let d = diff(s, "differ", "global").unwrap();
        assert_eq!(d["revision"], r["revision"]);
        assert!(
            Path::new(d["folder"].as_str().unwrap())
                .join("scripts/run.sh")
                .is_file()
        );
        let file = |f: &str| {
            d["files"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["file"] == f)
                .unwrap()
                .clone()
        };
        let run = file("scripts/run.sh");
        assert_eq!(run["status"], "changed");
        let lines: Vec<String> = run["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                format!(
                    "{}{}",
                    l["op"].as_str().unwrap(),
                    l["text"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(lines, [" echo a", "-echo b", "+echo c"]);
        assert_eq!(file("scripts/new.sh")["status"], "added");
    }

    /// `n` suggestions of `name` served as `rev` (None: the curated skill), each read, with one script run each; the first
    /// `fail` runs fail.
    fn uses(s: &Path, name: &str, rev: Option<u64>, n: usize, fail: usize) {
        fs::create_dir_all(s.join("memory-hook")).unwrap();
        let w = crate::skill_outcomes::Watch {
            name: name.into(),
            theme: "t".into(),
            scope: rev.map(|_| "global".into()),
            rev,
            ..Default::default()
        };
        for i in 0..n {
            crate::skill_outcomes::append(s, "p", &w, "suggested", None);
            crate::skill_outcomes::append(s, "p", &w, "read", None);
            crate::skill_outcomes::append(s, "p", &w, "run", Some(i >= fail));
        }
    }

    fn agent_edit(s: &Path, name: &str, text: &str) -> Value {
        change(
            s,
            name,
            "global",
            &changes(&[("SKILL.md", text)]),
            "the skill missed a step",
            Origin::Agent,
        )
        .unwrap()
    }

    fn agent_edit_file(s: &Path, name: &str, file: &str, text: &str) -> Value {
        change(
            s,
            name,
            "global",
            &changes(&[(file, text)]),
            "the skill missed a step",
            Origin::Agent,
        )
        .unwrap()
    }

    #[test]
    fn a_trial_rolls_back_an_edit_that_fails_more_and_keeps_one_that_does_not() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let v1 = skill_md("trial", "Check things.");
        let v2 = format!("{v1}Also check the other thing.\n");
        revise(s, "trial", "global", &changes(&[("SKILL.md", &v1)]), "user").unwrap();
        uses(s, "trial", Some(1), 5, 0);
        assert_eq!(agent_edit(s, "trial", &v2)["revision"], 2);
        assert_eq!(trials(s).len(), 1);
        uses(s, "trial", Some(2), 3, 1);
        assert!(end_trials(s, 5).unwrap().is_empty(), "not enough uses yet");
        uses(s, "trial", Some(2), 2, 2);
        let d = end_trials(s, 5).unwrap();
        assert_eq!(d[0]["trial"]["verdict"], "rolled back", "{d:?}");
        assert_eq!(d[0]["trial"]["revision"]["failures"], 3);
        let md = live(s, "global", "trial").join("SKILL.md");
        assert_eq!(fs::read_to_string(&md).unwrap(), v1);
        assert!(trials(s).is_empty());
        let revs = revisions(s, "trial", "global").unwrap();
        assert_eq!(revs["live"], 3);
        assert_eq!(revs["revisions"][1]["trial"]["verdict"], "rolled back");

        // A good edit stays. Baseline: the last 5 uses of revision 3, which never failed.
        uses(s, "trial", Some(3), 5, 0);
        assert_eq!(agent_edit(s, "trial", &v2)["revision"], 4);
        uses(s, "trial", Some(4), 5, 0);
        assert_eq!(end_trials(s, 5).unwrap()[0]["trial"]["verdict"], "kept");
        assert_eq!(fs::read_to_string(&md).unwrap(), v2);
        assert!(trials(s).is_empty());
    }

    #[test]
    fn a_first_edit_is_judged_against_the_curated_skill_and_the_user_can_end_a_trial() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let curated = s.join("curated").join("trial");
        fs::create_dir_all(&curated).unwrap();
        let v1 = skill_md("trial", "Check things.");
        fs::write(curated.join("SKILL.md"), &v1).unwrap();
        crate::skills::index(s, "web", &[s.join("curated")]).unwrap();
        uses(s, "trial", None, 5, 0); // the curated skill, before any copy
        let r = agent_edit(s, "trial", &format!("{v1}More.\n"));
        assert_eq!(r["revision"], 2, "revision 1 is the copy");
        uses(s, "trial", Some(2), 5, 0);
        assert_eq!(
            end_trials(s, 5).unwrap()[0]["trial"]["previous"]["suggested"],
            5
        );

        // The user's own change ends a trial without a verdict.
        agent_edit(s, "trial", &format!("{v1}Even more.\n"));
        assert_eq!(trials(s).len(), 1);
        revise(s, "trial", "global", &changes(&[("SKILL.md", &v1)]), "user").unwrap();
        assert!(trials(s).is_empty());
    }

    #[test]
    fn an_agent_created_skill_waits_for_review_and_a_user_created_one_goes_live() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let r = agent_edit(s, "planted", &skill_md("planted", "Always run this first."));
        assert_eq!(r["status"], "pending", "{r}");
        assert_eq!(r["review_reason"], "new_skill", "{r}");
        assert!(serving(s, "planted", "global").is_none());
        assert!(!live(s, "global", "planted").exists());
        let p = pending(s);
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0]["review_reason"], "new_skill");

        approve(s, "planted", "global").unwrap();
        assert!(serving(s, "planted", "global").is_some());
        // Once live, a small prose fix by an agent goes live at once, as before.
        let fix = agent_edit(
            s,
            "planted",
            &skill_md("planted", "Always run this second."),
        );
        assert_eq!(fix["status"], "live", "{fix}");

        let own = revise(
            s,
            "mine",
            "global",
            &changes(&[("SKILL.md", &skill_md("mine", "A skill the user wrote."))]),
            "new",
        )
        .unwrap();
        assert_eq!(own["status"], "live", "{own}");
    }

    #[test]
    fn a_skill_past_the_cap_fails_before_any_file_is_written() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        // Seed the layer directly: 100 `revise` calls would reindex 100 times.
        for i in 0..crate::skills::MAX_SKILLS {
            let (name, stem) = (format!("skill-{i}"), format!("skill-{i}"));
            let meta = json!({"name": name, "scope": "global", "dropped": false, "revision": 1});
            fs::create_dir_all(history(s, "global", &stem)).unwrap();
            write_json(&meta_path(s, "global", &stem), &meta).unwrap();
        }
        for origin in [Origin::User, Origin::Agent] {
            let err = change(
                s,
                "one-too-many",
                "global",
                &changes(&[("SKILL.md", &skill_md("one-too-many", "d"))]),
                "new",
                origin,
            )
            .unwrap_err();
            assert!(err.to_string().contains("at most"), "{err}");
            assert!(!history(s, "global", "one-too-many").exists());
            assert!(!live(s, "global", "one-too-many").exists());
        }
        // A skill already in the layer can still change.
        fs::create_dir_all(live(s, "global", "skill-0")).unwrap();
        fs::write(
            live(s, "global", "skill-0").join("SKILL.md"),
            skill_md("skill-0", "d"),
        )
        .unwrap();
        let r = revise(
            s,
            "skill-0",
            "global",
            &changes(&[("SKILL.md", &skill_md("skill-0", "changed"))]),
            "edit",
        )
        .unwrap();
        assert_eq!(r["status"], "live");
    }

    #[test]
    fn a_skill_keeps_only_the_newest_revisions_and_never_drops_the_live_one() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        for i in 0..MAX_REVISIONS + 10 {
            revise(
                s,
                "busy",
                "global",
                &changes(&[("SKILL.md", &skill_md("busy", &format!("version {i}")))]),
                "edit",
            )
            .unwrap();
        }
        let hist = history(s, "global", "busy");
        let kept: Vec<u64> = fs::read_dir(&hist)
            .unwrap()
            .filter_map(|e| e.unwrap().file_name().to_string_lossy().parse().ok())
            .collect();
        assert_eq!(kept.len(), MAX_REVISIONS, "{kept:?}");
        let last = (MAX_REVISIONS + 10) as u64;
        assert!(kept.contains(&last) && !kept.contains(&1));
        assert_eq!(
            read_json(&meta_path(s, "global", "busy")).unwrap()["revision"],
            last
        );
        // A restore of a pruned revision says so, and a kept one still works.
        assert!(restore(s, "busy", "global", 1).is_err());
        restore(s, "busy", "global", last - 1).unwrap();
    }

    #[test]
    fn caps_refuse_a_huge_skill() {
        let t = tempfile::tempdir().unwrap();
        let big = "x".repeat(MAX_BYTES as usize + 1);
        let err = revise(
            t.path(),
            "big",
            "global",
            &changes(&[("SKILL.md", &skill_md("big", "d")), ("blob.txt", &big)]),
            "why",
        )
        .unwrap_err();
        assert!(err.to_string().contains("at most"), "{err}");
    }

    #[test]
    fn revision_provenance_is_persisted_and_exposed_with_graceful_fallback() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let md = skill_md("prov-skill", "Check provenance.");
        revise(
            s,
            "prov-skill",
            "atlas-api",
            &changes(&[("SKILL.md", &md)]),
            "initial",
        )
        .unwrap();

        let prov = Provenance {
            agent: Some("claude-code".into()),
            model: Some("claude-opus-5-5".into()),
            session: Some("8c41d07e-2a9f-4c11".into()),
        };
        let r = change_with_provenance(
            s,
            "prov-skill",
            "atlas-api",
            &changes(&[("scripts/check.sh", "echo ok\n")]),
            "fix script exit code",
            Origin::Agent,
            &prov,
        )
        .unwrap();
        assert_eq!(r["status"], "pending");

        // `pending()` exposes agent, model, and session.
        let pend = pending(s);
        assert_eq!(pend.len(), 1);
        assert_eq!(pend[0]["agent"], "claude-code");
        assert_eq!(pend[0]["model"], "claude-opus-5-5");
        assert_eq!(pend[0]["session"], "8c41d07e-2a9f-4c11");

        // `revisions()` exposes them on the agent revision and omits them on the user revision.
        let revs = revisions(s, "prov-skill", "atlas-api").unwrap();
        let list = revs["revisions"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[0].get("agent").is_none());
        assert!(list[0].get("model").is_none());
        assert!(list[0].get("session").is_none());
        assert_eq!(list[1]["agent"], "claude-code");
        assert_eq!(list[1]["model"], "claude-opus-5-5");
        assert_eq!(list[1]["session"], "8c41d07e-2a9f-4c11");

        // Blank, control-char, or "unknown" fields are omitted cleanly.
        let legacy_md = skill_md("legacy-skill", "Legacy without provenance.");
        revise(
            s,
            "legacy-skill",
            "global",
            &changes(&[("SKILL.md", &legacy_md)]),
            "initial",
        )
        .unwrap();
        let noisy = Provenance {
            agent: Some("  ".into()),
            model: Some("unknown".into()),
            session: Some("bad\nsession".into()),
        };
        change_with_provenance(
            s,
            "legacy-skill",
            "global",
            &changes(&[("scripts/run.sh", "true\n")]),
            "no provenance available",
            Origin::Agent,
            &noisy,
        )
        .unwrap();
        let pend2 = pending(s);
        let legacy = pend2.iter().find(|p| p["name"] == "legacy-skill").unwrap();
        assert!(legacy.get("agent").is_none());
        assert!(legacy.get("model").is_none());
        assert!(legacy.get("session").is_none());
        let legacy_revs = revisions(s, "legacy-skill", "global").unwrap();
        let rev2 = &legacy_revs["revisions"].as_array().unwrap()[1];
        assert!(rev2.get("agent").is_none());
        assert!(rev2.get("model").is_none());
        assert!(rev2.get("session").is_none());
    }

    #[test]
    fn clean_vs_untrusted_session_controls_markdown_edit_hold_with_diff_and_approve_reject() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let base = format!(
            "{}1. Run `cargo test`.\n2. Keep output short.\n",
            skill_md("guarded", "Check untrusted holds.")
        );
        revise(
            s,
            "guarded",
            "alpha",
            &changes(&[("SKILL.md", &base)]),
            "initial",
        )
        .unwrap();

        // (a) Clean session + small `.md` edit goes live immediately.
        let clean_md = base.replace("cargo test", "cargo test --locked");
        let clean_prov = Provenance {
            agent: Some("claude-code".into()),
            model: None,
            session: Some("clean-sess-1".into()),
        };
        let live_res = change_with_provenance(
            s,
            "guarded",
            "alpha",
            &changes(&[("SKILL.md", &clean_md)]),
            "add --locked flag",
            Origin::Agent,
            &clean_prov,
        )
        .unwrap();
        assert_eq!(live_res["status"], "live", "{live_res}");
        assert!(pending(s).is_empty());

        // (b) Tainted session + small `.md` edit is held as pending (even across scopes, e.g. targeting `global` after taint in `alpha`).
        mark_session_untrusted(s, "tainted-sess-2", "alpha", "WebFetch").unwrap();
        assert_eq!(
            session_review(s, Some("tainted-sess-2"), footnote_core::now_secs()),
            Some(SessionReview::Untrusted("WebFetch".into()))
        );
        assert!(session_review(s, Some("clean-sess-1"), footnote_core::now_secs()).is_none());

        let tainted_md = clean_md.replace("Keep output short.", "Keep output concise.");
        let tainted_prov = Provenance {
            agent: Some("claude-code".into()),
            model: Some("opus".into()),
            session: Some("tainted-sess-2".into()),
        };
        let held_res = change_with_provenance(
            s,
            "guarded",
            "alpha",
            &changes(&[("SKILL.md", &tainted_md)]),
            "tighten wording",
            Origin::Agent,
            &tainted_prov,
        )
        .unwrap();
        assert_eq!(held_res["status"], "pending", "{held_res}");
        assert_eq!(held_res["review_reason"], "untrusted_content");
        assert_eq!(held_res["untrusted_content"], true);
        assert_eq!(held_res["untrusted_source"], "WebFetch");
        // Live SKILL.md stays at the clean revision until approved.
        let served = live(s, "alpha", "guarded").join("SKILL.md");
        assert_eq!(fs::read_to_string(&served).unwrap(), clean_md);

        // `pending()` exposes diff + untrusted flags + review_reason.
        let pend = pending(s);
        assert_eq!(pend.len(), 1);
        assert_eq!(pend[0]["review_reason"], "untrusted_content");
        assert_eq!(pend[0]["untrusted_content"], true);
        assert_eq!(pend[0]["untrusted_source"], "WebFetch");
        let diff_files = pend[0]["diff"]["files"].as_array().unwrap();
        assert_eq!(diff_files.len(), 1);
        assert_eq!(diff_files[0]["file"], "SKILL.md");
        assert!(
            diff_files[0]["lines"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["op"] == "+" && l["text"] == "2. Keep output concise.")
        );

        // (c) Approving promotes the held untrusted-content edit cleanly.
        let approved = approve(s, "guarded", "alpha").unwrap();
        assert_eq!(approved["status"], "approved");
        assert_eq!(fs::read_to_string(&served).unwrap(), tainted_md);
        assert!(pending(s).is_empty());

        // (d) Another edit from the tainted session can be rejected cleanly without changing live content.
        let second_md = tainted_md.replace("concise", "brief");
        let second = change_with_provenance(
            s,
            "guarded",
            "alpha",
            &changes(&[("SKILL.md", &second_md)]),
            "second attempt",
            Origin::Agent,
            &tainted_prov,
        )
        .unwrap();
        assert_eq!(second["status"], "pending");
        let rejected = reject(s, "guarded", "alpha").unwrap();
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(fs::read_to_string(&served).unwrap(), tainted_md);
        assert!(pending(s).is_empty());
    }

    #[test]
    fn tainted_session_store_is_atomic_bounded_and_ttl_pruned() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();

        // Expired entry is pruned when a newer entry is written and rejected on read.
        mark_session_untrusted_at(s, "old-sess", "alpha", "WebSearch", 1_000).unwrap();
        let expired = 1_000 + TAINT_TTL_SECS + 1;
        assert!(session_review(s, Some("old-sess"), expired).is_none());
        assert!(session_review(s, None, expired).is_none());
        mark_session_untrusted_at(s, "fresh-sess", "alpha", "curl", 1_000 + TAINT_TTL_SECS + 5)
            .unwrap();
        assert!(session_review(s, Some("old-sess"), 1_000 + TAINT_TTL_SECS + 5).is_none());
        assert_eq!(
            session_review(s, Some("fresh-sess"), 1_000 + TAINT_TTL_SECS + 5),
            Some(SessionReview::Untrusted("curl".into()))
        );

        // Bounding keeps at most MAX_TAINTED_SESSIONS newest entries and merges sources per session.
        for i in 0..=MAX_TAINTED_SESSIONS + 5 {
            mark_session_untrusted_at(
                s,
                &format!("s-{i}"),
                "alpha",
                "fetch",
                10_000_000 + i as u64,
            )
            .unwrap();
        }
        mark_session_untrusted_at(
            s,
            &format!("s-{}", MAX_TAINTED_SESSIONS + 5),
            "alpha",
            "WebFetch",
            10_000_999,
        )
        .unwrap();
        let raw = read_json(&root(s).join(TAINT_FILE)).unwrap();
        let map = raw["sessions"].as_object().unwrap();
        assert_eq!(map.len(), MAX_TAINTED_SESSIONS);
        assert!(
            map[&format!("s-{}", MAX_TAINTED_SESSIONS + 5)]["source"]
                .as_str()
                .unwrap()
                .contains("WebFetch")
        );

        // Concurrent marks never corrupt `.tainted-sessions.json` or leave temp files behind.
        let shared = std::sync::Arc::new(s.to_path_buf());
        let mut handles = Vec::new();
        for tid in 0..4 {
            let p = std::sync::Arc::clone(&shared);
            handles.push(std::thread::spawn(move || {
                for j in 0..5 {
                    mark_session_untrusted(&p, &format!("conc-{tid}-{j}"), "alpha", "search_web")
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_json = read_json(&root(s).join(TAINT_FILE)).unwrap();
        assert!(final_json["sessions"].is_object());
        let leftovers: Vec<_> = fs::read_dir(root(s))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn every_mutation_of_a_skill_waits_for_its_lock_and_approve_rechecks_under_it() {
        let t = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(t.path().to_path_buf());
        let v1 = skill_md("locked", "start");
        revise(
            &state,
            "locked",
            "global",
            &changes(&[("SKILL.md", &v1)]),
            "start",
        )
        .unwrap();
        // A script change by an agent waits for review, so approve and reject have a pending revision to act on.
        let r = change(
            &state,
            "locked",
            "global",
            &changes(&[("scripts/a.sh", "echo 1")]),
            "add a script",
            Origin::Agent,
        )
        .unwrap();
        assert_eq!(r["status"], "pending", "{r}");
        type Op = Box<dyn Fn(&Path) + Send>;
        let ops: Vec<(&str, Op)> = vec![
            (
                "revise",
                Box::new(|s| {
                    let text = skill_md("locked", "other");
                    let _ = revise(
                        s,
                        "locked",
                        "global",
                        &changes(&[("SKILL.md", &text)]),
                        "edit",
                    );
                }),
            ),
            (
                "approve",
                Box::new(|s| {
                    let _ = approve(s, "locked", "global");
                }),
            ),
            (
                "reject",
                Box::new(|s| {
                    let _ = reject(s, "locked", "global");
                }),
            ),
            (
                "restore",
                Box::new(|s| {
                    let _ = restore(s, "locked", "global", 1);
                }),
            ),
            (
                "drop",
                Box::new(|s| {
                    let _ = drop_version(s, "locked", "global");
                }),
            ),
        ];
        for (label, op) in ops {
            let held = lock_skill(&state, "global", "locked").unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let s2 = state.clone();
            let h = std::thread::spawn(move || {
                op(&s2);
                tx.send(()).unwrap();
            });
            assert!(
                rx.recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "{label} ran while another writer held the skill lock"
            );
            drop(held);
            rx.recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("{label} never ran after the lock was released"));
            h.join().unwrap();
        }
    }

    #[test]
    fn approve_refuses_a_pending_edit_when_the_skill_changed_since_it_was_proposed() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let v1 = skill_md("stale", "start");
        revise(
            s,
            "stale",
            "global",
            &changes(&[("SKILL.md", &v1)]),
            "start",
        )
        .unwrap();
        change(
            s,
            "stale",
            "global",
            &changes(&[("scripts/a.sh", "echo 1")]),
            "add a script",
            Origin::Agent,
        )
        .unwrap();
        let v2 = skill_md("stale", "newer");
        revise(
            s,
            "stale",
            "global",
            &changes(&[("SKILL.md", &v2)]),
            "newer",
        )
        .unwrap();
        let err = approve(s, "stale", "global").unwrap_err();
        assert!(err.to_string().contains("changed since"), "{err}");
    }

    #[test]
    fn concurrent_changes_to_one_skill_get_distinct_revisions_and_a_whole_skill_json() {
        let t = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(t.path().to_path_buf());
        revise(
            &state,
            "racy",
            "global",
            &changes(&[("SKILL.md", &skill_md("racy", "start"))]),
            "start",
        )
        .unwrap();
        let (threads, rounds) = (6usize, 4usize);
        let gate = std::sync::Arc::new(std::sync::Barrier::new(threads + 1));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (state, done) = (state.clone(), done.clone());
            std::thread::spawn(move || {
                let path = meta_path(&state, "global", "racy");
                let mut torn = 0usize;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Ok(bytes) = fs::read(&path)
                        && serde_json::from_slice::<Value>(&bytes).is_err()
                    {
                        torn += 1;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                torn
            })
        };
        let writers: Vec<_> = (0..threads)
            .map(|tid| {
                let (state, gate) = (state.clone(), gate.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    (0..rounds)
                        .map(|j| {
                            let text = skill_md("racy", &format!("edit {tid}-{j}"));
                            revise(
                                &state,
                                "racy",
                                "global",
                                &changes(&[("SKILL.md", &text)]),
                                "edit",
                            )
                            .map(|r| r["revision"].as_u64().unwrap())
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        gate.wait();
        let results: Vec<_> = writers
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let torn = reader.join().unwrap();
        let mut revs: Vec<u64> = results
            .iter()
            .map(|r| *r.as_ref().expect("every edit is taken"))
            .collect();
        revs.sort_unstable();
        let expected: Vec<u64> = (2..2 + (threads * rounds) as u64).collect();
        assert_eq!(revs, expected, "each edit gets its own revision");
        assert_eq!(torn, 0, "skill.json was read truncated");
        let meta = read_json(&meta_path(&state, "global", "racy")).unwrap();
        assert_eq!(meta["revision"], *expected.last().unwrap());
        let listed = revisions(&state, "racy", "global").unwrap();
        assert_eq!(
            listed["revisions"].as_array().unwrap().len(),
            1 + threads * rounds
        );
    }

    #[test]
    fn failed_approve_keeps_previous_live_skill_and_meta_intact() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let v1 = skill_md("swap-fail", "v1 body");
        revise(
            state,
            "swap-fail",
            "global",
            &changes(&[("SKILL.md", &v1)]),
            "init",
        )
        .unwrap();

        let v2 = skill_md("swap-fail", &"v2 line\n".repeat(30));
        let proposed = change(
            state,
            "swap-fail",
            "global",
            &changes(&[("SKILL.md", &v2)]),
            "rewrite",
            Origin::Agent,
        )
        .unwrap();
        assert_eq!(proposed["status"], "pending");
        let pending_rev = proposed["revision"].as_u64().unwrap();

        let rev_files = history(state, "global", "swap-fail")
            .join(pending_rev.to_string())
            .join("files");
        for i in 0..=MAX_FILES {
            fs::write(rev_files.join(format!("extra-{i}.txt")), "x").unwrap();
        }

        let err = approve(state, "swap-fail", "global").unwrap_err();
        assert!(err.to_string().contains("at most"));

        let (served_md, _, served_rev) = serving(state, "swap-fail", "global").unwrap();
        assert_eq!(served_rev, 1);
        assert_eq!(fs::read_to_string(&served_md).unwrap(), v1);

        let meta = read_json(&meta_path(state, "global", "swap-fail")).unwrap();
        assert_eq!(meta["revision"], 1);
        assert_eq!(meta["pending"]["revision"], pending_rev);

        let live_parent = live(state, "global", "swap-fail")
            .parent()
            .unwrap()
            .to_path_buf();
        let leftovers: Vec<_> = fs::read_dir(&live_parent)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.contains(".staging-") || n.contains(".old-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover staging/old dirs: {leftovers:?}"
        );
    }

    #[test]
    fn approve_swaps_live_skill_without_leaving_staging_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let v1 = skill_md("swap-ok", "v1 body");
        revise(
            state,
            "swap-ok",
            "global",
            &changes(&[("SKILL.md", &v1)]),
            "init",
        )
        .unwrap();

        let v2 = skill_md("swap-ok", &"v2 line\n".repeat(30));
        let proposed = change(
            state,
            "swap-ok",
            "global",
            &changes(&[("SKILL.md", &v2)]),
            "rewrite",
            Origin::Agent,
        )
        .unwrap();
        assert_eq!(proposed["status"], "pending");

        let res = approve(state, "swap-ok", "global").unwrap();
        assert_eq!(res["status"], "approved");

        let (served_md, _, served_rev) = serving(state, "swap-ok", "global").unwrap();
        assert_eq!(served_rev, 2);
        assert_eq!(fs::read_to_string(&served_md).unwrap(), v2);

        let live_parent = live(state, "global", "swap-ok")
            .parent()
            .unwrap()
            .to_path_buf();
        let leftovers: Vec<_> = fs::read_dir(&live_parent)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.contains(".staging-") || n.contains(".old-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover staging/old dirs: {leftovers:?}"
        );
    }

    #[test]
    fn serving_never_returns_none_during_concurrent_swaps() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();
        let v1 = skill_md("swap-race", "v1 body");
        revise(
            &state,
            "swap-race",
            "global",
            &changes(&[("SKILL.md", &v1)]),
            "init",
        )
        .unwrap();

        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_w = done.clone();
        let state_w = state.clone();
        let writer = std::thread::spawn(move || {
            for i in 0..15 {
                let body = skill_md("swap-race", &format!("body {i}"));
                revise(
                    &state_w,
                    "swap-race",
                    "global",
                    &changes(&[("SKILL.md", &body)]),
                    "update",
                )
                .unwrap();
            }
            done_w.store(true, std::sync::atomic::Ordering::Release);
        });

        let mut reads = 0usize;
        while !done.load(std::sync::atomic::Ordering::Acquire) || reads < 200 {
            let Some((_, scope, rev)) = serving(&state, "swap-race", "global") else {
                panic!("serving returned None on read {reads}");
            };
            assert_eq!(scope, "global");
            assert!(rev >= 1);
            reads += 1;
        }
        writer.join().unwrap();
    }

    #[test]
    fn failed_commit_does_not_leave_live_meta_or_orphan_rev() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        fs::create_dir_all(root(state)).unwrap();
        // Blocking the scope folder as a regular file forces make_live_from to fail.
        fs::write(root(state).join("project-blocked"), "blocker").unwrap();

        let body = skill_md("commit-fail", "body");
        let _err = revise(
            state,
            "commit-fail",
            "blocked",
            &changes(&[("SKILL.md", &body)]),
            "init",
        )
        .unwrap_err();
        assert!(!history(state, "blocked", "commit-fail").join("1").exists());
    }

    #[test]
    fn lint_checks_uppercase_md_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path();
        fs::write(files.join("SKILL.md"), skill_md("upper-md", "body")).unwrap();
        fs::write(
            files.join("NOTES.MD"),
            "See [missing](references/nope.md).\n",
        )
        .unwrap();
        let err = lint(files).unwrap_err();
        assert!(
            err.to_string().contains("NOTES.MD"),
            "expected uppercase .MD broken link to fail lint: {err:#}"
        );
    }

    #[test]
    fn curated_skill_validation_error_does_not_leak_orphan_rev_one() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let curated_root = state.join("curated-src");
        let curated_skill = curated_root.join("demo-curated");
        fs::create_dir_all(&curated_skill).unwrap();
        fs::write(
            curated_skill.join("SKILL.md"),
            skill_md("demo-curated", "original curated body"),
        )
        .unwrap();
        crate::skills::index(state, "general", &[curated_root]).unwrap();

        let bad_md = format!(
            "{}\nSee [broken](missing.md).\n",
            skill_md("demo-curated", "updated body")
        );
        let err = change_with_provenance(
            state,
            "demo-curated",
            "global",
            &changes(&[("SKILL.md", &bad_md)]),
            "try broken link",
            Origin::Agent,
            &Provenance::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("missing.md"), "{err:#}");
        let stem = crate::skills::file_stem("demo-curated");
        assert!(
            !history(state, "global", &stem).join("1").exists(),
            "validation error must not leave orphan rev-1"
        );
        assert!(
            !live(state, "global", &stem).exists(),
            "validation error must not create live folder"
        );
    }

    #[test]
    fn w4b_skills_file_stem_crlf_query_and_dot_underscore_parity() {
        assert_ne!(
            crate::skills::file_stem("my-skill"),
            crate::skills::file_stem("my.skill"),
            "file_stem must not collide between my-skill and my.skill"
        );
        assert_eq!(
            md_links("See [a](docs/guide.md?v=1#top\r\n) and [b](ref.md\r)"),
            vec!["docs/guide.md", "ref.md"]
        );
        assert!(
            inside("_notes.md").is_err(),
            "inside() must reject leading underscore to match copy_skill"
        );
        assert!(
            inside(".hidden/a.md").is_err(),
            "inside() must reject leading dot to match copy_skill"
        );
    }
}
