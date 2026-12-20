//! Indirect memory recall for directly impacted code (depth-1 callers and dependents).

use super::{post_tool::has_memory_tag, pre_tool::is_non_personal_in_scope};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::path::Path;

/// Maximum number of indirect memories surfaced per pre-edit hook (#660).
pub(super) const INDIRECT_MEMORY_LIMIT: usize = 2;

/// Candidate fetch cap from `memory.db` before filtering and ranking.
const INDIRECT_FETCH_LIMIT: usize = 16;

/// Depth-1 caller reference reused from pre-edit impact analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DirectCallerRef {
    pub(super) path: String,
    pub(super) name: String,
    pub(super) is_test: bool,
}

/// Human-readable explanation of why an indirect memory is surfaced for an edit.
#[must_use]
pub(super) fn explanation_for_caller(path: &str, name: &str) -> String {
    if name.is_empty() || name == "<top-level>" {
        format!("via direct dependent {path}")
    } else {
        format!("via direct caller {path}::{name}")
    }
}

fn is_decision_or_fix(m: &Value) -> bool {
    matches!(m["kind"].as_str(), Some("fix" | "fact" | "decision"))
        || has_memory_tag(m, "decision")
        || has_memory_tag(m, "locked")
        || has_memory_tag(m, "gotcha")
}

fn priority_tier(m: &Value) -> u8 {
    if m["kind"].as_str() == Some("fix")
        || has_memory_tag(m, "locked")
        || has_memory_tag(m, "decision")
    {
        0
    } else {
        1
    }
}

fn attach_via_explanation(m: &mut Value, via: &str) {
    m["via"] = json!(via);
    let merged_origin = match m["origin"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(existing) => format!("{existing} · {via}"),
        None => via.to_string(),
    };
    m["origin"] = json!(merged_origin);
}

/// Surface at most [`INDIRECT_MEMORY_LIMIT`] anchored decisions or fixes from direct (depth-1)
/// callers or file dependents, preserving strict scope isolation and zero duplicates with direct hits.
#[cfg(test)]
pub(super) fn indirect_memories_for_edit(
    db: &Path,
    project: &str,
    edited_anchor: &str,
    direct_callers: &[DirectCallerRef],
    file_dependents: &[String],
    shown: &[i64],
    direct_memories: &[Value],
) -> Result<Vec<Value>> {
    if direct_callers.is_empty() && file_dependents.is_empty() {
        return Ok(Vec::new());
    }
    let conn = crate::app::open(db, false)?;
    indirect_memories_for_edit_with_conn(
        &conn,
        project,
        edited_anchor,
        direct_callers,
        file_dependents,
        shown,
        direct_memories,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn indirect_memories_for_edit_with_conn(
    conn: &rusqlite::Connection,
    project: &str,
    edited_anchor: &str,
    direct_callers: &[DirectCallerRef],
    file_dependents: &[String],
    shown: &[i64],
    direct_memories: &[Value],
) -> Result<Vec<Value>> {
    if direct_callers.is_empty() && file_dependents.is_empty() {
        return Ok(Vec::new());
    }
    let edited_norm = crate::memory::anchor(edited_anchor);
    let mut meta_by_anchor: HashMap<String, (String, bool)> = HashMap::new();
    let mut ordered_anchors: Vec<String> = Vec::new();
    let mut push_anchor = |raw: &str, via: String, is_test: bool| {
        let Some(norm) = crate::memory::anchor(raw) else {
            return;
        };
        if let Some(entry) = meta_by_anchor.get_mut(&norm) {
            if entry.1 && !is_test {
                *entry = (via, false);
            }
            return;
        }
        meta_by_anchor.insert(norm.clone(), (via, is_test));
        ordered_anchors.push(norm);
    };

    for caller in direct_callers {
        let via = explanation_for_caller(&caller.path, &caller.name);
        let caller_norm = crate::memory::anchor(&caller.path);
        if caller_norm.as_deref() != edited_norm.as_deref() {
            push_anchor(&caller.path, via.clone(), caller.is_test);
        }
        if !caller.name.is_empty() && caller.name != "<top-level>" {
            push_anchor(&caller.name, via.clone(), caller.is_test);
            let qualified = format!("{}::{}", caller.path, caller.name);
            push_anchor(&qualified, via, caller.is_test);
        }
    }

    for dep in file_dependents {
        let dep_norm = crate::memory::anchor(dep);
        if dep_norm.as_deref() == edited_norm.as_deref() {
            continue;
        }
        let via = format!("via direct dependent {dep}");
        push_anchor(dep, via, false);
    }

    if ordered_anchors.is_empty() {
        return Ok(Vec::new());
    }

    let hits = crate::memory::anchored_in_scope_with_anchor(
        conn,
        &ordered_anchors,
        Some(project),
        INDIRECT_FETCH_LIMIT,
    )?;
    if hits.is_empty() {
        return Ok(Vec::new());
    }

    let direct_ids: HashSet<i64> = direct_memories
        .iter()
        .filter_map(|m| m["id"].as_i64())
        .collect();
    let mut seen_ids: HashSet<i64> = HashSet::new();
    let mut candidates: Vec<(bool, u8, Value)> = Vec::new();

    for mut m in hits {
        let Some(id) = m["id"].as_i64() else {
            continue;
        };
        if shown.contains(&id) || direct_ids.contains(&id) || !seen_ids.insert(id) {
            continue;
        }
        if !is_non_personal_in_scope(&m, project) || !is_decision_or_fix(&m) {
            continue;
        }
        let matched = m["matched_anchor"].as_str().unwrap_or_default();
        let Some((via, is_test)) = meta_by_anchor.get(matched).cloned() else {
            continue;
        };
        attach_via_explanation(&mut m, &via);
        let tier = priority_tier(&m);
        candidates.push((is_test, tier, m));
    }

    candidates.sort_by_key(|a| (a.0, a.1));
    Ok(candidates
        .into_iter()
        .take(INDIRECT_MEMORY_LIMIT)
        .map(|(_, _, m)| m)
        .collect())
}
