//! Session taint tracking for agent skill reviews (#445).
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::Path;

use super::{Provenance, root};

pub(super) const TAINT_FILE: &str = ".tainted-sessions.json";
pub(super) const TAINT_LOCK: &str = ".tainted-sessions.lock";
pub(super) const TAINT_TTL_SECS: u64 = 7 * 86_400;
pub(super) const MAX_TAINTED_SESSIONS: usize = 200;
pub(super) const MAX_SOURCE_LEN: usize = 120;

fn load_sessions(path: &Path) -> Result<Option<Map<String, Value>>> {
    footnote_core::no_links(path)?;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let records: Value = serde_json::from_slice(&footnote_core::bounded_read(path)?)?;
    let sessions = records["sessions"]
        .as_object()
        .context("invalid session trust records")?;
    ensure!(
        sessions
            .values()
            .all(|v| v["at_unix"].as_u64().is_some() && v["source"].as_str().is_some()),
        "invalid session trust record"
    );
    Ok(Some(sessions.clone()))
}

pub(super) fn clean_taint_source(raw: &str) -> String {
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

pub(super) fn merge_taint_sources(existing: Option<&str>, new_source: &str) -> String {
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

pub(super) fn mark_session_untrusted_at(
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
    let mut sessions = load_sessions(&path)?.unwrap_or_default();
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
pub(super) enum SessionReview {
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
pub(super) fn session_review(
    state: &Path,
    session_id: Option<&str>,
    now_secs: u64,
) -> Option<SessionReview> {
    let dir = root(state);
    let path = dir.join(TAINT_FILE);
    let lock_path = dir.join(TAINT_LOCK);
    if footnote_core::no_links(&lock_path).is_err() {
        return Some(SessionReview::Unverified);
    }
    let lock = match fs::OpenOptions::new().read(true).open(&lock_path) {
        Ok(lock) => lock,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return match load_sessions(&path) {
                Ok(None) => None,
                _ => Some(SessionReview::Unverified),
            };
        }
        Err(_) => return Some(SessionReview::Unverified),
    };
    if lock.lock_shared().is_err() || footnote_core::no_links(&lock_path).is_err() {
        return Some(SessionReview::Unverified);
    }
    let sessions = match load_sessions(&path) {
        Ok(Some(sessions)) => sessions,
        _ => return Some(SessionReview::Unverified),
    };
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
