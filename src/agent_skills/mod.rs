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
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// The reserved theme the agent layer is indexed under.
pub const THEME: &str = "agent";
/// Caps on one skill: a skill is instructions and small scripts, not a project.
const MAX_FILES: usize = 200;
/// Revisions kept per skill; older ones that are not live, pending or on trial are deleted.
const MAX_REVISIONS: usize = 50;
const MAX_BYTES: u64 = 2 * 1024 * 1024;

mod lint;
mod review;
mod taint;
#[cfg(test)]
mod tests;
mod trials;

#[cfg(test)]
pub use self::review::change;
#[cfg(feature = "memory")]
pub use self::review::pending_count;
pub use self::review::{approve, diff, drop_version, reject, restore, revise, revisions};
#[cfg(any(test, feature = "memory"))]
pub use self::review::{change_with_provenance, pending};
#[cfg(any(test, feature = "memory"))]
pub use self::taint::mark_session_untrusted;
#[cfg(all(test, feature = "memory"))]
pub use self::taint::session_untrusted_source;
#[cfg(any(test, feature = "memory"))]
pub(crate) use self::taint::{SessionReview, session_review};
use self::trials::all;
#[cfg(feature = "memory")]
pub(crate) use self::trials::end_trials_with_rows;
pub use self::trials::{list, serving, trials};

#[cfg(test)]
use self::lint::{
    MAX_LINES, REWRITE_FLOOR, changed_lines, compared, lint, md_links, rewrite_limit,
};
#[cfg(test)]
use self::review::{line_diff, meta_path};
#[cfg(test)]
use self::taint::{MAX_TAINTED_SESSIONS, TAINT_FILE, TAINT_TTL_SECS, mark_session_untrusted_at};
#[cfg(test)]
use self::trials::end_trials;

pub(super) fn root(state: &Path) -> PathBuf {
    crate::skills::dir(state).join(THEME)
}

pub(super) fn scope_dir(scope: &str) -> String {
    if scope == "global" {
        "global".into()
    } else {
        format!("project-{}", crate::skills::file_stem(scope))
    }
}

pub(super) fn live(state: &Path, scope: &str, stem: &str) -> PathBuf {
    root(state).join(scope_dir(scope)).join(stem)
}

pub(super) fn history(state: &Path, scope: &str, stem: &str) -> PathBuf {
    root(state)
        .join(".history")
        .join(scope_dir(scope))
        .join(stem)
}

pub(super) fn check(name: &str, scope: &str) -> Result<String> {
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

pub(super) fn sha256(path: &Path) -> Option<String> {
    footnote_core::no_links(path).ok()?;
    let bytes = footnote_core::bounded_read(path).ok()?;
    Some(footnote_core::hash(&bytes))
}

pub(super) fn read_json(path: &Path) -> Option<Value> {
    footnote_core::no_links(path).ok()?;
    serde_json::from_slice(&footnote_core::bounded_read(path).ok()?).ok()
}

/// Writes JSON through a temp file and a rename, so a concurrent reader sees the old or the new file, never a torn one.
pub(super) fn write_json(path: &Path, v: &Value) -> Result<()> {
    crate::atomic::write_bytes_atomic(path, &serde_json::to_vec_pretty(v)?)
        .with_context(|| format!("writing {}", path.display()))
}

pub(super) const SKILL_LOCK: &str = ".lock";

/// Holds one skill's exclusive lock until dropped (the file closes, which releases it). Every mutation of a skill takes
/// it, so revision numbers, `skill.json` and the live folder change one writer at a time, across processes too (#265).
/// Not re-entrant: a function that holds it calls only `_locked` helpers.
pub(super) struct SkillLock {
    _file: fs::File,
}

pub(super) fn lock_skill(state: &Path, scope: &str, stem: &str) -> Result<SkillLock> {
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
pub(super) fn inside(rel: &str) -> Result<PathBuf> {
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
pub(super) fn copy_skill(from: &Path, to: &Path) -> Result<()> {
    let (mut files, mut bytes) = (0usize, 0u64);
    footnote_core::no_links(from)?;
    footnote_core::no_links(to)?;
    fs::create_dir_all(to)?;
    footnote_core::no_links(to)?;
    let walk = walkdir::WalkDir::new(from)
        .follow_root_links(false)
        .min_depth(1)
        .into_iter();
    for e in walk.filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !n.starts_with('_') && !n.starts_with('.') && n != "node_modules"
    }) {
        let e = e?;
        footnote_core::no_links(e.path())?;
        let rel = e.path().strip_prefix(from)?;
        let dst = to.join(rel);
        if e.file_type().is_dir() {
            footnote_core::no_links(&dst)?;
            fs::create_dir_all(&dst)?;
        } else if e.file_type().is_file() {
            footnote_core::no_links(&dst)?;
            files += 1;
            bytes += e.metadata()?.len();
            ensure!(
                files <= MAX_FILES && bytes <= MAX_BYTES,
                "{}: a skill holds at most {MAX_FILES} files and {} MB",
                from.display(),
                MAX_BYTES / 1024 / 1024
            );
            fs::copy(e.path(), &dst)?;
        }
    }
    Ok(())
}

/// Refuses a skill folder past the caps.
pub(super) fn fits(dir: &Path) -> Result<()> {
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
pub(super) fn curated(state: &Path, name: &str) -> Option<(String, PathBuf)> {
    crate::skills::themes_on(state)
        .into_iter()
        .filter(|(theme, _)| theme != THEME)
        .find_map(|(theme, map)| {
            let skill = map.values().find(|s| s["name"] == name)?;
            let md = PathBuf::from(skill["path"].as_str()?);
            Some((theme, md.parent()?.to_path_buf()))
        })
}

pub(super) fn next_revision(hist: &Path) -> u64 {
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
pub(super) fn ensure_room(state: &Path, meta: Option<&Value>) -> Result<()> {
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
pub(super) fn prune_revisions(hist: &Path, meta: &Value) {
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

pub(super) const MAX_PROVENANCE_LEN: usize = 120;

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
