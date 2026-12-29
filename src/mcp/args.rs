//! Parsers of MCP tool arguments. Error strings are part of the tool contract.

use super::{MAX_FILTER, MAX_LIMIT, MAX_QUERY};
use anyhow::{Context, Result, bail};
use serde_json::Value;

/// An optional array of at most `max_items` strings of at most `max_bytes` bytes each, with the caller's own errors.
#[cfg(feature = "memory")]
pub(super) fn bounded_strings(
    value: Option<&Value>,
    max_items: usize,
    max_bytes: usize,
    bad_list: &'static str,
    bad_entry: &'static str,
) -> Result<Vec<String>> {
    match value {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(a)) if a.len() <= max_items => a
            .iter()
            .map(|t| {
                t.as_str()
                    .filter(|s| s.len() <= max_bytes)
                    .map(str::to_string)
                    .context(bad_entry)
            })
            .collect(),
        Some(_) => bail!(bad_list),
    }
}

#[cfg(feature = "memory")]
pub(super) fn anchors_arg(args: &Value) -> Result<Vec<String>> {
    bounded_strings(
        args.get("anchors"),
        32,
        MAX_FILTER,
        "`anchors` must be an array of at most 32 strings",
        "`anchors` entries must be bounded strings",
    )
}

/// `tags`: an optional array of at most ten strings (each one validated by the memory store).
#[cfg(feature = "memory")]
pub(super) fn tags_arg(args: &Value) -> Result<Vec<String>> {
    bounded_strings(
        args.get("tags"),
        10,
        usize::MAX,
        "`tags` must be an array of at most 10 strings",
        "`tags` must be strings",
    )
}

pub(super) fn int_arg(args: &Value, key: &str) -> Result<i64> {
    match args.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .with_context(|| format!("`{key}` must be an integer (got {n})")),
        Some(_) => bail!("`{key}` must be an integer"),
        None => bail!("`{key}` is required (integer)"),
    }
}

pub(super) fn limit_arg(args: &Value, default: i64) -> Result<usize> {
    let n = match args.get("limit") {
        None | Some(Value::Null) => default,
        _ => int_arg(args, "limit")?,
    };
    if !(1..=MAX_LIMIT as i64).contains(&n) {
        bail!("`limit` must be 1..{MAX_LIMIT} (got {n})");
    }
    Ok(n as usize)
}

pub(super) fn query_arg(args: &Value) -> Result<String> {
    let q = match args.get("query") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => bail!("`query` must be a string"),
        None => bail!("`query` is required (1..{MAX_QUERY} bytes)"),
    };
    if q.trim().is_empty() || q.len() > MAX_QUERY {
        bail!("`query` must be 1..{MAX_QUERY} bytes");
    }
    Ok(q)
}

pub(super) fn enum_arg(args: &Value, key: &str, allowed: &[&str], default: &str) -> Result<String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default.to_string()),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(s.clone()),
        Some(Value::String(s)) => bail!("`{key}` must be one of {allowed:?} (got {s:?})"),
        Some(_) => bail!("`{key}` must be a string"),
    }
}

/// A boolean argument that may be left out.
pub(super) fn optional_bool_opt(args: &Value, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => bail!("`{key}` must be a boolean"),
    }
}

pub(super) fn optional_bool(args: &Value, key: &str) -> Result<bool> {
    Ok(optional_bool_opt(args, key)?.unwrap_or(false))
}

pub(super) fn optional_text(args: &Value, key: &str, max: usize) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }
            if s.chars().count() > max {
                bail!("`{key}` exceeds {max} characters");
            }
            Ok(Some(s.to_string()))
        }
        Some(_) => bail!("`{key}` must be a string"),
    }
}

pub(super) fn per_session_arg(args: &Value) -> Result<Option<usize>> {
    match args.get("per_session") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) if (1..=20).contains(&n) => Ok(Some(n)),
            _ => bail!("`per_session` must be an integer from 1 to 20"),
        },
    }
}

pub(super) fn filters_arg(args: &Value) -> Result<crate::records::Filters> {
    let status = optional_text(args, "status", MAX_FILTER)?;
    if let Some(ref s) = status
        && !["proposal", "validated", "superseded"].contains(&s.as_str())
    {
        bail!("`status` must be one of proposal, validated, superseded (got {s:?})");
    }
    Ok(crate::records::Filters {
        technology: optional_text(args, "technology", MAX_FILTER)?,
        project: optional_text(args, "project", MAX_FILTER)?,
        tested_version: optional_text(args, "tested_version", MAX_FILTER)?,
        status,
        per_source: match args.get("per_source") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) if (1..=20).contains(&n) => Some(n as usize),
                _ => bail!("`per_source` must be an integer from 1 to 20"),
            },
        },
        only: None,
        only_set: None,
    })
}
