// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Small IPC, edit-plan, and memory-scope helpers shared between `hook`, `mcp`, and `daemon`
//! so `src/hook` has no non-test dependency on `src/mcp`.

#[cfg(feature = "memory")]
use anyhow::Result;
#[cfg(feature = "memory")]
use rusqlite::Connection;
#[cfg(feature = "memory")]
use serde_json::{Value, json};
#[cfg(feature = "memory")]
use std::path::PathBuf;

/// Largest single request line accepted (bytes); larger lines are refused.
pub(crate) const MAX_LINE: usize = 1_000_000;

#[cfg(any(feature = "code", feature = "memory"))]
pub(crate) type EditChunk = (String, Option<String>, bool);

#[cfg(any(feature = "code", feature = "memory"))]
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "code", derive(serde::Serialize, serde::Deserialize))]
pub(crate) enum EditChange {
    /// Replace old text with new text, optionally at every matching occurrence.
    Replace(Vec<EditChunk>),
    /// Replace the entire file.
    Rewrite(String),
}

#[cfg(feature = "code")]
impl EditChange {
    pub(crate) fn ranges(&self, current: &str) -> Vec<footnote_code::LineRange> {
        match self {
            Self::Replace(chunks) => {
                let pick = |all| {
                    chunks
                        .iter()
                        .filter(|c| c.2 == all)
                        .map(|(old, new, _)| (old.as_str(), new.as_deref()))
                        .collect::<Vec<_>>()
                };
                let mut ranges = footnote_code::replacement_ranges(current, &pick(false), false);
                ranges.extend(footnote_code::replacement_ranges(
                    current,
                    &pick(true),
                    true,
                ));
                ranges
            }
            Self::Rewrite(new) => footnote_code::changed_ranges(current, new),
        }
    }
}

#[cfg(feature = "memory")]
pub(crate) fn is_non_personal_in_scope(m: &Value, project: &str) -> bool {
    let project = crate::memory::normalize_scope(project);
    if project.is_empty() || project == "personal" {
        return false;
    }
    let scope = m["scope"]
        .as_str()
        .map(crate::memory::normalize_scope)
        .unwrap_or_default();
    scope != "personal" && (scope == "global" || scope == project)
}

#[cfg(feature = "memory")]
pub(crate) fn anchored_edit_memories(
    conn: &Connection,
    anchor: &str,
    project: &str,
    shown: &[i64],
) -> Result<(usize, Vec<Value>)> {
    let mut list =
        crate::memory::anchored_in_scope(conn, &[anchor.to_string()], Some(project), 10)?;
    list.retain(|m| is_non_personal_in_scope(m, project));
    let raw_count = list.len();
    list.retain(|m| m["id"].as_i64().is_some_and(|id| !shown.contains(&id)));
    list.truncate(3);
    Ok((raw_count, list))
}

/// Recall with the memories anchored at `anchors` ahead. When those alone fill `limit`, nothing ranked could be
/// shown, so the search is skipped.
#[cfg(feature = "memory")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn recall_around_anchors(
    c: &Connection,
    query: &str,
    project: &str,
    limit: usize,
    models: &[PathBuf],
    tags: &[String],
    anchors: &[String],
    per_session: Option<usize>,
) -> Result<Value> {
    let resolved = models
        .iter()
        .map(|path| crate::semantic::resolve(path))
        .collect::<Result<Vec<_>>>()?;
    recall_around_anchors_resolved(
        c,
        query,
        project,
        limit,
        &resolved,
        tags,
        anchors,
        per_session,
        None,
        None,
    )
}

#[cfg(feature = "memory")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn recall_around_anchors_resolved(
    c: &Connection,
    query: &str,
    project: &str,
    limit: usize,
    models: &[crate::semantic::ResolvedModel],
    tags: &[String],
    anchors: &[String],
    per_session: Option<usize>,
    reranker: Option<footnote_search::rerank::RerankConfig>,
    min_rerank_logit: Option<f32>,
) -> Result<Value> {
    let anchored = if anchors.is_empty() {
        Vec::new()
    } else {
        crate::memory::anchored_in_scope(c, anchors, Some(project), limit)?
    };
    let full = if anchored.len() >= limit && limit > 0 {
        let mut probe = json!({ "memories": [] });
        crate::memory::merge_anchored_memories(
            c,
            &mut probe,
            anchored.clone(),
            tags,
            per_session,
            limit,
        )?;
        probe["memories"].as_array().map_or(0, Vec::len) >= limit
    } else {
        false
    };
    let mut v = crate::memory::recall_with_options_resolved(
        c,
        query,
        Some(project),
        if full { 0 } else { limit },
        models,
        tags,
        crate::memory::RecallOptions {
            per_session,
            reranker,
            min_rerank_logit,
            ..Default::default()
        },
    )?;
    if full && models.is_empty() {
        // The mode a keyword ranking reports, so a skipped one reads the same.
        v["mode"] = "lexical_fts5".into();
    }
    crate::memory::merge_anchored_memories(c, &mut v, anchored, tags, per_session, limit)?;
    Ok(v)
}
