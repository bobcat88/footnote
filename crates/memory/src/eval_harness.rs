// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Test-only helpers shared by the `eval` harnesses. Each harness keeps its own report types,
//! fixtures and percentile formula.

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};

/// One memory seeded into a fresh evaluation database. `S` is the session column: `&str`, or
/// `Option<&str>` for a harness that also seeds session-less rows.
#[derive(Debug, Clone, Copy)]
pub struct MemorySpec<S = &'static str> {
    pub id_tag: &'static str,
    pub text: &'static str,
    pub kind: &'static str,
    pub scope: &'static str,
    pub observed_at: &'static str,
    pub session: S,
    pub tags: &'static [&'static str],
}

/// Save `corpus` through the real `remember` path, returning each `id_tag` with its stored id.
pub(crate) fn seed_corpus<S: Copy + Into<Value>>(
    conn: &mut Connection,
    corpus: &[MemorySpec<S>],
    origin: &str,
) -> Result<Vec<(&'static str, i64)>> {
    let batch: Vec<Value> = corpus
        .iter()
        .map(|spec| {
            json!({
                "kind": spec.kind,
                "scope": spec.scope,
                "text": spec.text,
                "observed_at": spec.observed_at,
                "session": Into::<Value>::into(spec.session),
                "tags": spec.tags,
            })
        })
        .collect();
    let out = crate::remember(conn, &Value::Array(batch), &[], origin)?;
    let stored = out["stored"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing stored array in remember output: {out}"))?;
    anyhow::ensure!(
        stored.len() == corpus.len(),
        "expected {} stored rows, got {}: {out}",
        corpus.len(),
        stored.len()
    );
    corpus
        .iter()
        .zip(stored)
        .map(|(spec, item)| {
            let id = item["id"].as_i64().ok_or_else(|| {
                anyhow::anyhow!("failed to extract stored id for {}: {item}", spec.id_tag)
            })?;
            Ok((spec.id_tag, id))
        })
        .collect()
}

pub(crate) fn lookup_id(map: &[(&'static str, i64)], tag: &str) -> Option<i64> {
    map.iter().find(|(k, _)| *k == tag).map(|(_, id)| *id)
}

pub(crate) fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub(crate) fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// `num` as a percentage of `den`; an empty denominator counts as 0%.
pub(crate) fn pct_or_zero(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        (num as f64) * 100.0 / (den as f64)
    }
}

/// Like [`pct_or_zero`], but an empty denominator counts as 100% (nothing to preserve was lost).
pub(crate) fn pct_or_100(num: usize, den: usize) -> f64 {
    if den == 0 {
        100.0
    } else {
        pct_or_zero(num, den)
    }
}
