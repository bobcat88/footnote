//! Skill revision lifecycle: change, revise, approve, reject, pending, diff, restore, drop.
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

use super::lint::{commit, make_live_from, prose_only, rewrite, stage_and_validate};
use super::taint::{SessionReview, session_review};
use super::trials::{all, reindex_skill, trial};
use super::{
    Origin, Provenance, check, curated, ensure_room, history, inside, live, lock_skill,
    prune_revisions, read_json, sha256, write_json,
};

/// A skill whose `skill.json` marks it as not served, or the reply that says so.
#[derive(Serialize)]
struct Dropped<'a> {
    name: &'a str,
    scope: &'a str,
    dropped: bool,
}

/// What `approve` and `reject` did.
#[derive(Serialize)]
struct Settled<'a> {
    name: &'a str,
    scope: &'a str,
    revision: u64,
    status: &'static str,
}

/// The external content a session had read before it proposed the change (#58).
#[derive(Default, Serialize)]
struct Taint<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    untrusted_content: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    untrusted_source: Option<&'a str>,
}

pub(super) fn meta_path(state: &Path, scope: &str, stem: &str) -> PathBuf {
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
    let mut meta = match read_json(&meta_file) {
        Some(meta) => meta,
        None => serde_json::to_value(Dropped {
            name,
            scope,
            dropped: true,
        })?,
    };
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
            goes_live,
            &Provenance::default(),
        )?;
        seeded_rev = Some(base_n);
        let digest = sha256(&folder.join("SKILL.md")).unwrap_or_default();
        meta["base"] = format!("{name}@{digest}").into();
        meta["base_path"] = serde_json::to_value(&folder)?;
        if goes_live {
            meta["revision"] = base_n.into();
            meta["dropped"] = false.into();
            Some(target.clone())
        } else {
            if let Err(e) = set_status(state, scope, &stem, base_n, "baseline") {
                let _ = fs::remove_dir_all(history(state, scope, &stem).join(base_n.to_string()));
                return Err(e);
            }
            meta["dropped"] = true.into();
            Some(
                history(state, scope, &stem)
                    .join(base_n.to_string())
                    .join("files"),
            )
        }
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
                if goes_live {
                    let _ = fs::remove_dir_all(&target);
                }
            }
            return Err(e);
        }
    };
    if goes_live {
        meta["revision"] = n.into();
        meta["dropped"] = false.into();
        // An agent's edit is on trial against what it replaced (#447); the user's own change ends any trial.
        meta["trial"] = trial(origin == Origin::Agent, n, &live_before);
    } else {
        let base = if meta["dropped"] == false {
            meta["revision"].clone()
        } else {
            Value::Null
        };
        #[derive(Serialize)]
        struct Pending {
            revision: u64,
            base_revision: Value,
            #[serde(skip_serializing_if = "Option::is_none")]
            diff_base: Option<u64>,
        }
        meta["pending"] = serde_json::to_value(Pending {
            revision: n,
            base_revision: base,
            diff_base: seeded_rev,
        })?;
        let rev_meta = history(state, scope, &stem)
            .join(n.to_string())
            .join("meta.json");
        if let Some(mut m) = read_json(&rev_meta) {
            if let Some(rr) = review_reason {
                m["review_reason"] = rr.into();
            }
            if let Some(held) = &held {
                m["rewrite"] = held.clone();
            }
            if let Some(src) = taint {
                m["untrusted_content"] = true.into();
                m["untrusted_source"] = src.as_str().into();
            }
            write_json(&rev_meta, &m)?;
        }
    }
    write_json(&meta_file, &meta)?;
    prune_revisions(&history(state, scope, &stem), &meta);
    if goes_live {
        reindex_skill(state, name, scope, true)?;
    }
    #[derive(Serialize)]
    struct Changed<'a> {
        name: &'a str,
        scope: &'a str,
        revision: u64,
        status: &'static str,
        path: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        review_reason: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rewrite: Option<Value>,
        #[serde(flatten)]
        taint: Taint<'a>,
    }
    Ok(serde_json::to_value(Changed {
        name,
        scope,
        revision: n,
        status: if goes_live { "live" } else { "pending" },
        path: target.join("SKILL.md"),
        review_reason,
        rewrite: held,
        taint: Taint {
            untrusted_content: taint.map(|_| true),
            untrusted_source: taint.map(String::as_str),
        },
    })?)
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

pub(super) fn set_status(
    state: &Path,
    scope: &str,
    stem: &str,
    n: u64,
    status: &str,
) -> Result<()> {
    let path = history(state, scope, stem)
        .join(n.to_string())
        .join("meta.json");
    let mut m = read_json(&path).context("revision metadata")?;
    m["status"] = status.into();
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
    let trial_base = pending["diff_base"]
        .as_u64()
        .map(Value::from)
        .unwrap_or_else(|| live_now.clone());
    meta["revision"] = n.into();
    meta["dropped"] = false.into();
    meta["pending"] = Value::Null;
    meta["trial"] = trial(true, n, &trial_base);
    write_json(&meta_file, &meta)?;
    reindex_skill(state, name, scope, true)?;
    Ok(serde_json::to_value(Settled {
        name,
        scope,
        revision: n,
        status: "approved",
    })?)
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
    Ok(serde_json::to_value(Settled {
        name,
        scope,
        revision: n,
        status: "rejected",
    })?)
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

#[derive(Serialize)]
struct PendingChange<'a> {
    name: &'a str,
    scope: &'a str,
    revision: u64,
    reason: &'a Value,
    changed: &'a Value,
    at: &'a Value,
    by: &'a Value,
    rewrite: &'a Value,
    review_reason: &'a str,
    diff: Value,
    files: PathBuf,
    #[serde(flatten)]
    taint: Taint<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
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
            let tainted = rev["untrusted_content"] == true;
            let source = rev["untrusted_source"].as_str().filter(|s| !s.is_empty());
            let proposer = |key| Provenance::clean(rev.get(key).and_then(Value::as_str));
            serde_json::to_value(PendingChange {
                name,
                scope,
                revision: n,
                reason: &rev["reason"],
                changed: &rev["changed"],
                at: &rev["at"],
                by: &rev["by"],
                rewrite: &rev["rewrite"],
                review_reason,
                diff: diff(state, name, scope).unwrap_or(Value::Null),
                files: history(state, scope, &crate::skills::file_stem(name))
                    .join(n.to_string())
                    .join("files"),
                taint: Taint {
                    untrusted_content: tainted.then_some(true),
                    untrusted_source: source.filter(|_| tainted),
                },
                agent: proposer("agent"),
                model: proposer("model"),
                session: proposer("session"),
            })
            .ok()
        })
        .collect()
}

/// Lines of context kept around each change, the most lines shown per file, and the largest table the line diff builds.
pub(super) const DIFF_CONTEXT: usize = 3;
pub(super) const DIFF_LINES: usize = 400;
pub(super) const DIFF_CELLS: usize = 4_000_000;
/// The longest folded run that keeps its lines for unfolding; a longer one is only counted.
pub(super) const DIFF_FOLD: usize = 500;

#[derive(Serialize)]
struct SkillDiff<'a> {
    name: &'a str,
    scope: &'a str,
    revision: u64,
    base_revision: &'a Value,
    folder: &'a Path,
    files: Vec<FileDiff<'a>>,
}

#[derive(Serialize)]
struct FileDiff<'a> {
    file: &'a str,
    status: &'static str,
    lines: Vec<Value>,
    /// Why there are no lines to show.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
}

fn read_optional_bounded(path: &Path) -> Result<Option<Vec<u8>>> {
    match footnote_core::bounded_read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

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
    footnote_core::no_links(&new)?;
    let old = meta["pending"]["base_revision"]
        .as_u64()
        .or_else(|| meta["pending"]["diff_base"].as_u64())
        .map(|b| hist.join(b.to_string()).join("files"));
    if let Some(ref d) = old {
        footnote_core::no_links(d)?;
    }
    let rev = read_json(&hist.join(n.to_string()).join("meta.json")).unwrap_or_default();
    let mut files = Vec::new();
    for rel in rev["changed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let Ok(path) = inside(rel) else { continue };
        let before = match old.as_ref() {
            Some(d) => read_optional_bounded(&d.join(&path))?,
            None => None,
        };
        let after = read_optional_bounded(&new.join(&path))?;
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
        let (lines, note) = match lines {
            Ok(lines) => (lines, None),
            Err(note) => (Vec::new(), Some(note)),
        };
        files.push(FileDiff {
            file: rel,
            status,
            lines,
            note,
        });
    }
    Ok(serde_json::to_value(SkillDiff {
        name,
        scope,
        revision: n,
        base_revision: &meta["pending"]["base_revision"],
        folder: &new,
        files,
    })?)
}

/// One line of a diff, with its number on each side that has it.
#[derive(Clone, Copy, Serialize)]
struct DiffLine<'a> {
    op: &'static str,
    text: &'a str,
    old: Option<usize>,
    new: Option<usize>,
}

/// Unchanged lines folded into one row, or the row that ends a diff too long to show.
#[derive(Serialize)]
struct Fold<'a> {
    op: &'static str,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<&'a [DiffLine<'a>]>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum DiffRow<'a> {
    Line(DiffLine<'a>),
    Fold(Fold<'a>),
}

/// A line diff by longest common subsequence: `{op, text, old, new}` with op " ", "-" or "+" and each side's line number
/// (null on the side without the line), runs of unchanged lines far from a
/// change folded into one "…" line. Identical leading and trailing lines are trimmed before building the table.
/// `None` when the differing middle is too large for the table.
pub(super) fn line_diff(a: &str, b: &str) -> Option<Vec<Value>> {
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
    let line = |op, text, old, new| DiffLine { op, text, old, new };
    // Lines are counted from 1.
    let mut ops: Vec<DiffLine<'_>> = Vec::with_capacity(prefix + ma.len() + mb.len() + suffix);
    for (idx, text) in a.iter().take(prefix).enumerate() {
        ops.push(line(" ", text, Some(idx + 1), Some(idx + 1)));
    }
    let (mut i, mut j) = (0, 0);
    while i < ma.len() || j < mb.len() {
        if i < ma.len() && j < mb.len() && ma[i] == mb[j] {
            let (old, new) = (prefix + i + 1, prefix + j + 1);
            ops.push(line(" ", ma[i], Some(old), Some(new)));
            (i, j) = (i + 1, j + 1);
        } else if i < ma.len() && (j == mb.len() || t[(i + 1) * w + j] >= t[i * w + j + 1]) {
            ops.push(line("-", ma[i], Some(prefix + i + 1), None));
            i += 1;
        } else {
            ops.push(line("+", mb[j], None, Some(prefix + j + 1)));
            j += 1;
        }
    }
    let a_tail = a.len() - suffix;
    let b_tail = b.len() - suffix;
    for s in 0..suffix {
        let (old, new) = (a_tail + s + 1, b_tail + s + 1);
        ops.push(line(" ", a[a_tail + s], Some(old), Some(new)));
    }
    let near = |k: usize| {
        ops[k.saturating_sub(DIFF_CONTEXT)..(k + DIFF_CONTEXT + 1).min(ops.len())]
            .iter()
            .any(|l| l.op != " ")
    };
    let folded = |text, lines| {
        DiffRow::Fold(Fold {
            op: "…",
            text,
            lines,
        })
    };
    // A folded run keeps its lines (up to DIFF_FOLD) so the reviewer can unfold the context around a change.
    let fold = |from: usize, to: usize| {
        let n = to - from;
        if n <= DIFF_FOLD {
            let text = format!("{n} unchanged line{}", if n == 1 { "" } else { "s" });
            folded(text, Some(&ops[from..to]))
        } else {
            let text = format!("{n} unchanged lines (open the folder to read them)");
            folded(text, None)
        }
    };
    let mut out = Vec::new();
    let mut skipped = 0;
    for (k, op) in ops.iter().enumerate() {
        if op.op == " " && !near(k) {
            skipped += 1;
            continue;
        }
        if skipped > 0 {
            out.push(fold(k - skipped, k));
            skipped = 0;
        }
        if out.len() >= DIFF_LINES {
            out.push(folded("more changes: open the folder".into(), None));
            break;
        }
        out.push(DiffRow::Line(*op));
    }
    if skipped > 0 {
        out.push(fold(ops.len() - skipped, ops.len()));
    }
    out.iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .ok()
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
    #[derive(Serialize)]
    struct Revisions<'a> {
        name: &'a str,
        scope: &'a str,
        live: Option<&'a Value>,
        base: &'a Value,
        revisions: Vec<Value>,
    }
    Ok(serde_json::to_value(Revisions {
        name,
        scope,
        live: (meta["dropped"] != true).then_some(&meta["revision"]),
        base: &meta["base"],
        revisions: list,
    })?)
}

/// Makes revision `n` live again, as a new revision: nothing is deleted.
pub fn restore(state: &Path, name: &str, scope: &str, n: u64) -> Result<Value> {
    restore_as(state, name, scope, n, &format!("restored revision {n}"))
}

pub(super) fn restore_as(
    state: &Path,
    name: &str,
    scope: &str,
    n: u64,
    reason: &str,
) -> Result<Value> {
    let stem = check(name, scope)?;
    let _lock = lock_skill(state, scope, &stem)?;
    restore_locked(state, name, scope, &stem, n, reason)
}

/// `restore_as` for a caller that already holds the skill's lock.
pub(super) fn restore_locked(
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
    meta["revision"] = made.into();
    meta["dropped"] = false.into();
    meta["trial"] = Value::Null;
    write_json(&meta_file, &meta)?;
    prune_revisions(&history(state, scope, stem), &meta);
    reindex_skill(state, name, scope, true)?;
    #[derive(Serialize)]
    struct Restored<'a> {
        name: &'a str,
        scope: &'a str,
        revision: u64,
        restored: u64,
    }
    Ok(serde_json::to_value(Restored {
        name,
        scope,
        revision: made,
        restored: n,
    })?)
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
    meta["dropped"] = true.into();
    meta["trial"] = Value::Null;
    write_json(&meta_file, &meta)?;
    reindex_skill(state, name, scope, false)?;
    Ok(serde_json::to_value(Dropped {
        name,
        scope,
        dropped: true,
    })?)
}

#[cfg(test)]
mod trust_error_tests {
    use super::*;

    #[test]
    fn unreadable_or_malformed_trust_holds_small_edit() {
        for contents in [
            Some("not json"),
            Some("{\"sessions\": []}"),
            Some("{\"sessions\": {\"session\": {}}}"),
            None,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let state = tmp.path();
            let base = "---\nname: guarded\ndescription: Check trust state.\n---\n# guarded\nRun cargo test.\n";
            let changes = |text: &str| Map::from_iter([("SKILL.md".into(), text.into())]);
            revise(state, "guarded", "global", &changes(base), "initial").unwrap();
            super::super::taint::mark_session_untrusted(state, "other", "global", "WebFetch")
                .unwrap();
            let path = super::super::root(state).join(super::super::taint::TAINT_FILE);
            if let Some(contents) = contents {
                fs::write(&path, contents).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            }
            assert!(
                super::super::taint::mark_session_untrusted(state, "another", "global", "WebFetch")
                    .is_err()
            );
            let result = change_with_provenance(
                state,
                "guarded",
                "global",
                &changes(&base.replace("cargo test", "cargo test --locked")),
                "small edit",
                Origin::Agent,
                &Provenance {
                    session: Some("session".into()),
                    ..Provenance::default()
                },
            )
            .unwrap();
            assert_eq!(result["status"], "pending", "{result}");
            assert_eq!(result["review_reason"], "unverified_session");
        }
    }
}
