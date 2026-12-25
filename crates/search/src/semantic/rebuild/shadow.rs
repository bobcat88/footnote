//! Lazy opt-in shadow embedding spaces: resumable staging, verification gate, atomic activation,
//! one-step rollback, and explicit cleanup (#742).
//!
//! All three backing tables (`embedding_shadow_spaces`, `shadow_embeddings`,
//! `embedding_rollback_spaces`) are created lazily on first shadow write so default DB opens,
//! rebuilds, and searches never create them or pay any overhead. No model is downloaded and no
//! previous active space is deleted automatically.

// Opt-in module exposed via `semantic::rebuild::shadow`; `semantic/mod.rs` is intentionally
// left untouched in this slice (#742), so non-test lib builds do not yet call into it.
#![cfg_attr(not(test), allow(dead_code))]

use super::super::quant::{
    blob_i8, dot_kernel, dot_query_vnni_kernel, quantize_query_values, sum_i8_simd_prefix,
    validate_vector_blob,
};
use super::super::{chunk_vector_signature, record_signature};
use super::state::{
    corpus_rebuild_fingerprint, has_embedding_state_table, invalidate_needs_rebuild_clean,
};
use crate::store::{table_exists, write_tx};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const ROLLBACK_META_KIND: &str = "__meta__";
const ROLLBACK_META_ID: i64 = 0;

/// Lazy DDL for opt-in shadow staging and rollback storage.
/// Never added to `store::SCHEMA` or executed during normal opens/searches/rebuilds.
pub(crate) const SHADOW_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS embedding_shadow_spaces(
    model_id TEXT PRIMARY KEY,
    model_sha256 TEXT NOT NULL,
    helper_hash TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    corpus_generation INTEGER NOT NULL,
    manifest TEXT NOT NULL,
    dimension INTEGER NOT NULL,
    expected_chunks INTEGER NOT NULL,
    expected_records INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('staging','verified','activated')),
    replaces_model_id TEXT,
    verified_at TEXT,
    quality_json TEXT,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS shadow_embeddings(
    model_id TEXT NOT NULL REFERENCES embedding_shadow_spaces(model_id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    id INTEGER NOT NULL,
    signature TEXT NOT NULL,
    vector BLOB NOT NULL,
    PRIMARY KEY(model_id, kind, id)
);
CREATE TABLE IF NOT EXISTS embedding_rollback_spaces(
    model_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    id INTEGER NOT NULL,
    signature TEXT NOT NULL,
    vector BLOB NOT NULL,
    replaced_by TEXT NOT NULL,
    dimension INTEGER NOT NULL,
    saved_at TEXT NOT NULL,
    PRIMARY KEY(model_id, kind, id)
);
";

/// Lifecycle state of an isolated shadow embedding space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowState {
    Staging,
    Verified,
    Activated,
}

impl ShadowState {
    fn parse(s: &str) -> Result<Self> {
        match s {
            "staging" => Ok(Self::Staging),
            "verified" => Ok(Self::Verified),
            "activated" => Ok(Self::Activated),
            other => bail!("invalid shadow space state '{other}'"),
        }
    }
}

/// Immutable identity bound to a staged shadow space.
/// Any mismatch refuses unsafe resume unless the caller explicitly chooses isolated restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowFingerprint {
    pub model_id: String,
    pub model_sha256: String,
    pub helper_hash: String,
    pub schema_version: i64,
    pub corpus_generation: i64,
}

impl ShadowFingerprint {
    fn validate(&self) -> Result<()> {
        if self.model_id.is_empty() {
            bail!("shadow fingerprint model_id must not be empty");
        }
        if self.model_sha256.is_empty() {
            bail!("shadow fingerprint model_sha256 must not be empty");
        }
        if self.helper_hash.is_empty() {
            bail!("shadow fingerprint helper_hash must not be empty");
        }
        Ok(())
    }

    fn diff_fields(&self, other: &Self) -> Vec<&'static str> {
        let mut diff = Vec::new();
        if self.model_id != other.model_id {
            diff.push("model_id");
        }
        if self.model_sha256 != other.model_sha256 {
            diff.push("model_sha256");
        }
        if self.helper_hash != other.helper_hash {
            diff.push("helper_hash");
        }
        if self.schema_version != other.schema_version {
            diff.push("schema_version");
        }
        if self.corpus_generation != other.corpus_generation {
            diff.push("corpus_generation");
        }
        diff
    }
}

/// Policy when staging encounters an existing shadow space with a different fingerprint or spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MismatchPolicy {
    /// Fail closed without modifying existing staged rows or active embeddings.
    Refuse,
    /// Clear only this `model_id`'s shadow rows and restart staging with the new fingerprint.
    /// Never touches `embeddings`, `embedding_models`, `embedding_rollback_spaces`, or other models.
    RestartIsolated,
}

/// One vector entry staged into `shadow_embeddings`.
#[derive(Debug, Clone)]
pub struct ShadowVectorInput {
    pub kind: String,
    pub id: i64,
    pub signature: String,
    pub vector: Vec<u8>,
}

/// Parameters for a resumable batched shadow staging call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowBatchRequest<'a> {
    pub fingerprint: &'a ShadowFingerprint,
    pub manifest: &'a str,
    pub dimension: usize,
    pub expected_chunks: usize,
    pub expected_records: usize,
    pub mismatch_policy: MismatchPolicy,
    pub batch_size: usize,
}

/// Outcome of a `stage_shadow_batch` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowStageReport {
    pub model_id: String,
    pub restarted: bool,
    pub batches_committed: usize,
    pub staged_now: usize,
    pub skipped_existing: usize,
    pub total_staged: usize,
    pub total_expected: usize,
    pub state: ShadowState,
}

/// Metadata snapshot of a staged shadow space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowSpaceInfo {
    pub fingerprint: ShadowFingerprint,
    pub manifest: String,
    pub dimension: usize,
    pub expected_chunks: usize,
    pub expected_records: usize,
    pub state: ShadowState,
    pub replaces_model_id: Option<String>,
    pub verified_at: Option<String>,
    pub quality_json: Option<String>,
    pub updated_at: String,
}

/// One corpus item not yet staged (or with a stale signature) in `shadow_embeddings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingShadowEntry {
    pub kind: String,
    pub id: i64,
    pub signature: String,
    pub text: String,
}

/// One held-out retrieval query evaluated by `verify_shadow_space`.
#[derive(Debug, Clone)]
pub struct HeldOutQuery {
    pub query_id: String,
    pub query_vector: Vec<f64>,
    pub baseline_query_vector: Option<Vec<f64>>,
    pub expected_chunk_ids: Vec<i64>,
    pub top_k: usize,
}

/// Configuration for the verification gate required before activation.
#[derive(Debug, Clone)]
pub struct ShadowVerifyConfig<'a> {
    pub fingerprint: &'a ShadowFingerprint,
    pub held_out: &'a [HeldOutQuery],
    pub min_recall_at_k: f64,
    pub min_mrr: f64,
    pub max_rank_regression: Option<f64>,
}

/// Retrieval quality metrics produced on held-out queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeldOutQualityReport {
    pub queries: usize,
    pub recall_at_k: f64,
    pub mrr: f64,
    pub baseline_recall_at_k: Option<f64>,
    pub baseline_mrr: Option<f64>,
}

/// Full verification report persisted when passing and inspected before activation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowVerifyReport {
    pub model_id: String,
    pub fingerprint: ShadowFingerprint,
    pub dimension: usize,
    pub chunk_count: usize,
    pub record_count: usize,
    pub expected_chunks: usize,
    pub expected_records: usize,
    pub complete: bool,
    pub integrity_ok: bool,
    pub quality_ok: bool,
    pub quality: HeldOutQualityReport,
    pub passed: bool,
    pub failures: Vec<String>,
}

/// Outcome of an atomic shadow activation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowActivationReport {
    pub activated_model_id: String,
    pub replaced_model_id: Option<String>,
    pub activated_vectors: usize,
    pub rollback_vectors_saved: usize,
    pub activation_us: u64,
}

/// Outcome of a one-step rollback to the retained prior active space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowRollbackReport {
    pub rolled_back_model_id: String,
    pub restored_model_id: String,
    pub restored_vectors: usize,
    pub rollback_us: u64,
}

/// Which opt-in tables `cleanup_shadow_space` explicitly removes for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupScope {
    ShadowOnly,
    RollbackOnly,
    All,
}

/// Counts of rows deleted by an explicit `cleanup_shadow_space` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowCleanupReport {
    pub model_id: String,
    pub shadow_vectors_deleted: usize,
    pub shadow_spaces_deleted: usize,
    pub rollback_rows_deleted: usize,
}

/// Deterministic fault injection points for crash/rollback tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivationFault {
    None,
    BeforeBackup,
    AfterBackupBeforeSwap,
    AfterSwapBeforeCommit,
}

fn now_epoch_secs() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

fn ensure_shadow_schema(tx: &Connection) -> Result<()> {
    tx.execute_batch(SHADOW_SCHEMA)
        .context("create lazy shadow embedding tables")?;
    Ok(())
}

/// Returns `true` only if any of the three opt-in shadow tables currently exist.
pub fn shadow_tables_present(c: &Connection) -> Result<bool> {
    Ok(table_exists(c, "embedding_shadow_spaces")?
        || table_exists(c, "shadow_embeddings")?
        || table_exists(c, "embedding_rollback_spaces")?)
}

/// Compute a deterministic generation token from live corpus counts and revisions.
/// Changes whenever indexed chunks, sources, or records are added, deleted, or revised.
pub fn compute_corpus_generation(c: &Connection) -> Result<i64> {
    let fp = corpus_rebuild_fingerprint(c)?;
    let raw = format!(
        "{}:{}:{}:{}:{}:{}:{}:{}",
        fp.live_chunks,
        fp.max_chunk_id,
        fp.chunk_seq,
        fp.source_count,
        fp.source_rev,
        fp.record_count,
        fp.max_record_id,
        fp.record_rev
    );
    let digest = footnote_core::hash(raw.as_bytes());
    let hex_prefix = digest
        .get(..15)
        .context("corpus generation digest shorter than 15 hex chars")?;
    let val =
        i64::from_str_radix(hex_prefix, 16).context("parse corpus generation digest prefix")?;
    Ok(val)
}

fn load_space_row(c: &Connection, model_id: &str) -> Result<Option<ShadowSpaceInfo>> {
    if !table_exists(c, "embedding_shadow_spaces")? {
        return Ok(None);
    }
    let row = c
        .query_row(
            "SELECT model_id, model_sha256, helper_hash, schema_version, corpus_generation,
                    manifest, dimension, expected_chunks, expected_records, state,
                    replaces_model_id, verified_at, quality_json, updated_at
             FROM embedding_shadow_spaces WHERE model_id=?1",
            [model_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, String>(13)?,
                ))
            },
        )
        .optional()?;
    match row {
        None => Ok(None),
        Some((
            model_id,
            model_sha256,
            helper_hash,
            schema_version,
            corpus_generation,
            manifest,
            dimension,
            expected_chunks,
            expected_records,
            state_str,
            replaces_model_id,
            verified_at,
            quality_json,
            updated_at,
        )) => {
            if dimension <= 0 || expected_chunks < 0 || expected_records < 0 {
                bail!("corrupt shadow space metadata for model '{model_id}'");
            }
            Ok(Some(ShadowSpaceInfo {
                fingerprint: ShadowFingerprint {
                    model_id,
                    model_sha256,
                    helper_hash,
                    schema_version,
                    corpus_generation,
                },
                manifest,
                dimension: dimension as usize,
                expected_chunks: expected_chunks as usize,
                expected_records: expected_records as usize,
                state: ShadowState::parse(&state_str)?,
                replaces_model_id,
                verified_at,
                quality_json,
                updated_at,
            }))
        }
    }
}

/// Inspect metadata for `model_id` without creating any tables.
pub fn inspect_shadow_space(c: &Connection, model_id: &str) -> Result<Option<ShadowSpaceInfo>> {
    load_space_row(c, model_id)
}

/// List indexed chunks and records not yet staged (or with mismatched signatures) for `model_id`.
/// Ordered deterministically by `(kind, id)` so interrupted runs resume at the first missing item.
pub fn missing_shadow_entries(c: &Connection, model_id: &str) -> Result<Vec<MissingShadowEntry>> {
    let mut staged: HashMap<(u8, i64), String> = HashMap::new();
    if table_exists(c, "shadow_embeddings")? {
        let mut s =
            c.prepare("SELECT kind, id, signature FROM shadow_embeddings WHERE model_id=?1")?;
        let mut rows = s.query([model_id])?;
        while let Some(r) = rows.next()? {
            let kind: String = r.get(0)?;
            let kind = match kind.as_str() {
                "chunk" => 0,
                "record" => 1,
                _ => continue,
            };
            staged.insert((kind, r.get(1)?), r.get(2)?);
        }
    }

    let mut missing = Vec::new();
    {
        let mut s = c.prepare(
            "SELECT c.id, c.heading, c.text
             FROM chunks c CROSS JOIN sources s ON s.id=c.source_id
             WHERE s.status='indexed'
             ORDER BY c.id",
        )?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let heading: String = r.get(1)?;
            let text: String = r.get(2)?;
            let sig = chunk_vector_signature(&heading, &text);
            if staged.get(&(0, id)) != Some(&sig) {
                missing.push(MissingShadowEntry {
                    kind: "chunk".to_owned(),
                    id,
                    signature: sig,
                    text: super::super::chunk_text(&heading, &text),
                });
            }
        }
    }
    {
        let mut s =
            c.prepare("SELECT id, payload_sha256, revision, payload FROM records ORDER BY id")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let sha: String = r.get(1)?;
            let rev: i64 = r.get(2)?;
            let payload: String = r.get(3)?;
            let sig = record_signature(&sha, rev);
            if staged.get(&(1, id)) != Some(&sig) {
                missing.push(MissingShadowEntry {
                    kind: "record".to_owned(),
                    id,
                    signature: sig,
                    text: super::super::record_text(&payload)?,
                });
            }
        }
    }
    Ok(missing)
}

fn validate_entry(entry: &ShadowVectorInput, dimension: usize) -> Result<()> {
    if entry.kind != "chunk" && entry.kind != "record" {
        bail!("unsupported shadow embedding kind '{}'", entry.kind);
    }
    if entry.signature.is_empty() {
        bail!(
            "empty signature for shadow entry ({}, {})",
            entry.kind,
            entry.id
        );
    }
    validate_vector_blob(&entry.vector, dimension)?;
    Ok(())
}

/// Stage vectors into `shadow_embeddings` batch-by-batch.
/// Each batch commits in its own SQLite transaction so interrupted runs resume idempotently.
pub fn stage_shadow_batch(
    c: &Connection,
    req: &ShadowBatchRequest<'_>,
    entries: &[ShadowVectorInput],
) -> Result<ShadowStageReport> {
    stage_shadow_batch_impl(c, req, entries, None)
}

#[cfg(test)]
pub(super) fn stage_shadow_batch_stopping(
    c: &Connection,
    req: &ShadowBatchRequest<'_>,
    entries: &[ShadowVectorInput],
    max_batches: usize,
) -> Result<ShadowStageReport> {
    stage_shadow_batch_impl(c, req, entries, Some(max_batches))
}

fn stage_shadow_batch_impl(
    c: &Connection,
    req: &ShadowBatchRequest<'_>,
    entries: &[ShadowVectorInput],
    max_batches: Option<usize>,
) -> Result<ShadowStageReport> {
    req.fingerprint.validate()?;
    if req.dimension == 0 {
        bail!("shadow dimension must be greater than zero");
    }
    if req.batch_size == 0 {
        bail!("shadow batch_size must be greater than zero");
    }
    for entry in entries {
        validate_entry(entry, req.dimension)?;
    }

    let model_id = req.fingerprint.model_id.as_str();
    let now = now_epoch_secs();
    let (restarted, mut current_state) = write_tx(c, |tx| {
        ensure_shadow_schema(tx)?;
        let existing = load_space_row(tx, model_id)?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO embedding_shadow_spaces(
                        model_id, model_sha256, helper_hash, schema_version, corpus_generation,
                        manifest, dimension, expected_chunks, expected_records, state,
                        replaces_model_id, verified_at, quality_json, updated_at
                    ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'staging',NULL,NULL,NULL,?10)",
                    params![
                        req.fingerprint.model_id,
                        req.fingerprint.model_sha256,
                        req.fingerprint.helper_hash,
                        req.fingerprint.schema_version,
                        req.fingerprint.corpus_generation,
                        req.manifest,
                        req.dimension as i64,
                        req.expected_chunks as i64,
                        req.expected_records as i64,
                        now,
                    ],
                )?;
                Ok((false, ShadowState::Staging))
            }
            Some(info) => {
                let fp_diffs = info.fingerprint.diff_fields(req.fingerprint);
                let spec_diff = info.dimension != req.dimension
                    || info.manifest != req.manifest
                    || info.expected_chunks != req.expected_chunks
                    || info.expected_records != req.expected_records;
                if fp_diffs.is_empty() && !spec_diff {
                    Ok((false, info.state))
                } else {
                    match req.mismatch_policy {
                        MismatchPolicy::Refuse => {
                            let mut fields: Vec<&str> = fp_diffs;
                            if info.dimension != req.dimension {
                                fields.push("dimension");
                            }
                            if info.manifest != req.manifest {
                                fields.push("manifest");
                            }
                            if info.expected_chunks != req.expected_chunks {
                                fields.push("expected_chunks");
                            }
                            if info.expected_records != req.expected_records {
                                fields.push("expected_records");
                            }
                            bail!(
                                "shadow fingerprint mismatch for model '{model_id}' on [{}]; refusing unsafe resume",
                                fields.join(", ")
                            );
                        }
                        MismatchPolicy::RestartIsolated => {
                            // Clear ONLY this model's staged shadow rows; never touch active or other models.
                            tx.execute(
                                "DELETE FROM shadow_embeddings WHERE model_id=?1",
                                [model_id],
                            )?;
                            tx.execute(
                                "INSERT OR REPLACE INTO embedding_shadow_spaces(
                                    model_id, model_sha256, helper_hash, schema_version, corpus_generation,
                                    manifest, dimension, expected_chunks, expected_records, state,
                                    replaces_model_id, verified_at, quality_json, updated_at
                                ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'staging',NULL,NULL,NULL,?10)",
                                params![
                                    req.fingerprint.model_id,
                                    req.fingerprint.model_sha256,
                                    req.fingerprint.helper_hash,
                                    req.fingerprint.schema_version,
                                    req.fingerprint.corpus_generation,
                                    req.manifest,
                                    req.dimension as i64,
                                    req.expected_chunks as i64,
                                    req.expected_records as i64,
                                    now,
                                ],
                            )?;
                            Ok((true, ShadowState::Staging))
                        }
                    }
                }
            }
        }
    })?;

    let mut batches_committed = 0usize;
    let mut staged_now = 0usize;
    let mut skipped_existing = 0usize;

    for chunk in entries.chunks(req.batch_size) {
        if let Some(limit) = max_batches
            && batches_committed >= limit
        {
            bail!("shadow staging interrupted after {batches_committed} batches");
        }
        let batch_now = now_epoch_secs();
        let (batch_inserted, batch_skipped, demoted) = write_tx(c, |tx| {
            let mut sel = tx.prepare_cached(
                "SELECT signature, vector FROM shadow_embeddings WHERE model_id=?1 AND kind=?2 AND id=?3",
            )?;
            let mut ins = tx.prepare_cached(
                "INSERT INTO shadow_embeddings(model_id, kind, id, signature, vector) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(model_id, kind, id) DO NOTHING",
            )?;
            let mut inserted = 0usize;
            let mut skipped = 0usize;
            for entry in chunk {
                let changes = ins.execute(params![
                    model_id,
                    entry.kind,
                    entry.id,
                    entry.signature,
                    entry.vector
                ])?;
                if changes > 0 {
                    inserted += 1;
                    continue;
                }
                let existing: (String, Vec<u8>) = sel
                    .query_row(params![model_id, entry.kind, entry.id], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                if existing.0 == entry.signature && existing.1 == entry.vector {
                    skipped += 1;
                } else {
                    bail!(
                        "conflicting staged vector already exists for model '{model_id}' ({}, {})",
                        entry.kind,
                        entry.id
                    );
                }
            }
            let mut did_demote = false;
            if inserted > 0 {
                tx.execute(
                    "UPDATE embedding_shadow_spaces
                     SET state='staging', verified_at=NULL, quality_json=NULL, updated_at=?2
                     WHERE model_id=?1",
                    params![model_id, batch_now],
                )?;
                did_demote = true;
            }
            Ok((inserted, skipped, did_demote))
        })?;
        staged_now += batch_inserted;
        skipped_existing += batch_skipped;
        if demoted {
            current_state = ShadowState::Staging;
        }
        if batch_inserted > 0 {
            batches_committed += 1;
        }
    }

    let total_staged: i64 = c.query_row(
        "SELECT count(*) FROM shadow_embeddings WHERE model_id=?1",
        [model_id],
        |r| r.get(0),
    )?;
    Ok(ShadowStageReport {
        model_id: model_id.to_owned(),
        restarted,
        batches_committed,
        staged_now,
        skipped_existing,
        total_staged: total_staged.max(0) as usize,
        total_expected: req.expected_chunks + req.expected_records,
        state: current_state,
    })
}

fn evaluate_queries(
    vectors: &[(i64, &[u8])],
    dim: usize,
    queries: &[HeldOutQuery],
    use_baseline_query: bool,
) -> Result<(f64, f64)> {
    let mut total_recall = 0.0f64;
    let mut total_rr = 0.0f64;
    let mut decoded: Vec<(i64, f32, &[i8])> = Vec::with_capacity(vectors.len());
    for (id, blob) in vectors {
        let scale = validate_vector_blob(blob, dim)?;
        decoded.push((*id, scale, blob_i8(blob)));
    }
    let dot = dot_kernel();
    let vnni_query_dot = dot_query_vnni_kernel();

    for q in queries {
        let qv = if use_baseline_query {
            q.baseline_query_vector
                .as_deref()
                .unwrap_or(q.query_vector.as_slice())
        } else {
            q.query_vector.as_slice()
        };
        if q.top_k == 0 {
            bail!("held-out query '{}' has top_k=0", q.query_id);
        }
        if q.expected_chunk_ids.is_empty() {
            bail!(
                "held-out query '{}' has empty expected_chunk_ids",
                q.query_id
            );
        }
        if qv.len() != dim {
            bail!(
                "held-out query '{}' dimension {} does not match model dimension {dim}",
                q.query_id,
                qv.len()
            );
        }
        if !qv.iter().all(|x| x.is_finite()) {
            bail!(
                "held-out query '{}' contains non-finite coordinate",
                q.query_id
            );
        }
        let (qi, q_scale) = quantize_query_values(qv);
        if q_scale == 0.0 {
            bail!("held-out query '{}' has zero norm", q.query_id);
        }
        let sum_qi_simd = vnni_query_dot.map_or(0, |_| sum_i8_simd_prefix(&qi));
        let mut ranked: Vec<(i64, f64)> = decoded
            .iter()
            .map(|(id, row_scale, row_i8)| {
                let d = match vnni_query_dot {
                    Some(vnni) => vnni(row_i8, &qi, sum_qi_simd),
                    None => dot(row_i8, &qi),
                };
                let score = (d as f64) * (*row_scale as f64) * (q_scale as f64);
                (*id, score)
            })
            .collect();
        let top_k = q.top_k.min(ranked.len());
        let cmp = |a: &(i64, f64), b: &(i64, f64)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
        if top_k > 0 && top_k < ranked.len() {
            ranked.select_nth_unstable_by(top_k - 1, cmp);
            ranked[..top_k].sort_by(cmp);
        } else {
            ranked.sort_by(cmp);
        }

        let expected: HashSet<i64> = q.expected_chunk_ids.iter().copied().collect();
        let mut hits = 0usize;
        let mut rr = 0.0f64;
        for (idx, (id, _)) in ranked.iter().take(top_k).enumerate() {
            if expected.contains(id) {
                hits += 1;
                if rr == 0.0 {
                    rr = 1.0 / (idx as f64 + 1.0);
                }
            }
        }
        total_recall += (hits as f64) / (expected.len() as f64);
        total_rr += rr;
    }
    let n = queries.len() as f64;
    Ok((total_recall / n, total_rr / n))
}

/// Verify completeness, vector integrity, fingerprint match, and held-out retrieval quality.
/// Only spaces that pass every gate transition to `ShadowState::Verified`.
pub fn verify_shadow_space(
    c: &Connection,
    cfg: &ShadowVerifyConfig<'_>,
    baseline_model: Option<&str>,
) -> Result<ShadowVerifyReport> {
    cfg.fingerprint.validate()?;
    let model_id = cfg.fingerprint.model_id.as_str();
    let info = load_space_row(c, model_id)?
        .with_context(|| format!("shadow space '{model_id}' does not exist"))?;

    let mut failures = Vec::new();
    let fp_diffs = info.fingerprint.diff_fields(cfg.fingerprint);
    if !fp_diffs.is_empty() {
        failures.push(format!("fingerprint mismatch on [{}]", fp_diffs.join(", ")));
    }
    if !(0.0..=1.0).contains(&cfg.min_recall_at_k) || !cfg.min_recall_at_k.is_finite() {
        failures.push("min_recall_at_k must be finite and within [0.0, 1.0]".to_owned());
    }
    if !(0.0..=1.0).contains(&cfg.min_mrr) || !cfg.min_mrr.is_finite() {
        failures.push("min_mrr must be finite and within [0.0, 1.0]".to_owned());
    }

    // Load staged rows and validate integrity of every vector blob.
    let mut staged_chunks: HashMap<i64, (String, Vec<u8>)> = HashMap::new();
    let mut staged_records: HashMap<i64, String> = HashMap::new();
    let mut integrity_ok = true;
    {
        let mut s = c.prepare(
            "SELECT kind, id, signature, vector FROM shadow_embeddings WHERE model_id=?1 ORDER BY kind, id",
        )?;
        let mut rows = s.query([model_id])?;
        while let Some(r) = rows.next()? {
            let kind: String = r.get(0)?;
            let id: i64 = r.get(1)?;
            let sig: String = r.get(2)?;
            let blob_ref = r.get_ref(3)?;
            let blob = blob_ref.as_blob()?;
            if let Err(err) = validate_vector_blob(blob, info.dimension) {
                integrity_ok = false;
                failures.push(format!("corrupt vector ({kind}, {id}): {err}"));
            }
            match kind.as_str() {
                "chunk" => {
                    staged_chunks.insert(id, (sig, blob.to_vec()));
                }
                "record" => {
                    staged_records.insert(id, sig);
                }
                other => {
                    integrity_ok = false;
                    failures.push(format!(
                        "unknown shadow embedding kind '{other}' for id {id}"
                    ));
                }
            }
        }
    }

    // Completeness check against the live corpus.
    let mut complete = true;
    let mut live_chunks = 0usize;
    {
        let mut s = c.prepare(
            "SELECT c.id, c.heading, c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'",
        )?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let heading: String = r.get(1)?;
            let text: String = r.get(2)?;
            let sig = chunk_vector_signature(&heading, &text);
            match staged_chunks.get(&id) {
                None => {
                    complete = false;
                    failures.push(format!("missing shadow vector for chunk {id}"));
                }
                Some((stored_sig, _)) if stored_sig != &sig => {
                    complete = false;
                    failures.push(format!("stale signature for chunk {id}"));
                }
                Some(_) => {}
            }
            live_chunks += 1;
        }
    }
    if staged_chunks.len() != live_chunks {
        complete = false;
        failures.push(format!(
            "chunk count mismatch: staged {} vs live {live_chunks}",
            staged_chunks.len()
        ));
    }
    if live_chunks != info.expected_chunks {
        complete = false;
        failures.push(format!(
            "expected_chunks mismatch: live {live_chunks} vs metadata {}",
            info.expected_chunks
        ));
    }

    let mut live_records = 0usize;
    {
        let mut s = c.prepare("SELECT id, payload_sha256, revision FROM records")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let sha: String = r.get(1)?;
            let rev: i64 = r.get(2)?;
            let sig = record_signature(&sha, rev);
            match staged_records.get(&id) {
                None => {
                    complete = false;
                    failures.push(format!("missing shadow vector for record {id}"));
                }
                Some(stored_sig) if stored_sig != &sig => {
                    complete = false;
                    failures.push(format!("stale signature for record {id}"));
                }
                Some(_) => {}
            }
            live_records += 1;
        }
    }
    if staged_records.len() != live_records {
        complete = false;
        failures.push(format!(
            "record count mismatch: staged {} vs live {live_records}",
            staged_records.len()
        ));
    }
    if live_records != info.expected_records {
        complete = false;
        failures.push(format!(
            "expected_records mismatch: live {live_records} vs metadata {}",
            info.expected_records
        ));
    }

    // Held-out retrieval quality check.
    let mut quality = HeldOutQualityReport {
        queries: cfg.held_out.len(),
        recall_at_k: 0.0,
        mrr: 0.0,
        baseline_recall_at_k: None,
        baseline_mrr: None,
    };
    let mut quality_ok = true;
    if cfg.held_out.is_empty() {
        quality_ok = false;
        failures.push("held-out query set must not be empty".to_owned());
    } else if integrity_ok {
        let mut chunk_vecs: Vec<(i64, &[u8])> = staged_chunks
            .iter()
            .map(|(id, (_, blob))| (*id, blob.as_slice()))
            .collect();
        chunk_vecs.sort_by_key(|(id, _)| *id);
        match evaluate_queries(&chunk_vecs, info.dimension, cfg.held_out, false) {
            Ok((recall, mrr)) => {
                quality.recall_at_k = recall;
                quality.mrr = mrr;
                if recall < cfg.min_recall_at_k {
                    quality_ok = false;
                    failures.push(format!(
                        "held-out recall@k {recall:.4} below threshold {:.4}",
                        cfg.min_recall_at_k
                    ));
                }
                if mrr < cfg.min_mrr {
                    quality_ok = false;
                    failures.push(format!(
                        "held-out MRR {mrr:.4} below threshold {:.4}",
                        cfg.min_mrr
                    ));
                }
            }
            Err(err) => {
                quality_ok = false;
                failures.push(format!("held-out evaluation failed: {err}"));
            }
        }

        drop(chunk_vecs);
        drop(staged_chunks);
        if let Some(bm) = baseline_model {
            let base_dim: Option<i64> = c
                .query_row(
                    "SELECT dimension FROM embedding_models WHERE identity=?1",
                    [bm],
                    |r| r.get(0),
                )
                .optional()?;
            match base_dim {
                None => {
                    quality_ok = false;
                    failures.push(format!(
                        "baseline model '{bm}' not found in embedding_models"
                    ));
                }
                Some(bd) if bd > 0 => {
                    // All blobs share one buffer; `spans` holds each row's id and end offset.
                    let mut buffer: Vec<u8> = Vec::new();
                    let mut spans: Vec<(i64, usize)> = Vec::new();
                    let mut s = c.prepare(
                        "SELECT e.id, e.vector FROM embeddings e
                         JOIN chunks c ON c.id=e.id
                         JOIN sources s ON s.id=c.source_id
                         WHERE e.model=?1 AND e.kind='chunk' AND s.status='indexed'
                         ORDER BY e.id",
                    )?;
                    let mut rows = s.query([bm])?;
                    while let Some(r) = rows.next()? {
                        let id = r.get::<_, i64>(0)?;
                        buffer.extend_from_slice(r.get_ref(1)?.as_blob()?);
                        spans.push((id, buffer.len()));
                    }
                    let mut start = 0;
                    let base_vecs: Vec<(i64, &[u8])> = spans
                        .iter()
                        .map(|&(id, end)| {
                            let blob = &buffer[start..end];
                            start = end;
                            (id, blob)
                        })
                        .collect();
                    match evaluate_queries(&base_vecs, bd as usize, cfg.held_out, true) {
                        Ok((b_recall, b_mrr)) => {
                            quality.baseline_recall_at_k = Some(b_recall);
                            quality.baseline_mrr = Some(b_mrr);
                            if let Some(max_reg) = cfg.max_rank_regression {
                                if quality.recall_at_k + max_reg < b_recall {
                                    quality_ok = false;
                                    failures.push(format!(
                                        "recall@k regression: {:.4} vs baseline {:.4} (max_regression={max_reg:.4})",
                                        quality.recall_at_k, b_recall
                                    ));
                                }
                                if quality.mrr + max_reg < b_mrr {
                                    quality_ok = false;
                                    failures.push(format!(
                                        "MRR regression: {:.4} vs baseline {:.4} (max_regression={max_reg:.4})",
                                        quality.mrr, b_mrr
                                    ));
                                }
                            }
                        }
                        Err(err) => {
                            quality_ok = false;
                            failures.push(format!("baseline evaluation failed: {err}"));
                        }
                    }
                }
                Some(_) => {
                    quality_ok = false;
                    failures.push(format!("invalid dimension for baseline model '{bm}'"));
                }
            }
        }
    } else {
        quality_ok = false;
    }

    let passed =
        fp_diffs.is_empty() && complete && integrity_ok && quality_ok && failures.is_empty();
    let quality_json = serde_json::to_string(&quality)?;
    let now = now_epoch_secs();
    write_tx(c, |tx| {
        if passed {
            tx.execute(
                "UPDATE embedding_shadow_spaces
                 SET state='verified', verified_at=?2, quality_json=?3, updated_at=?2
                 WHERE model_id=?1",
                params![model_id, now, quality_json],
            )?;
        } else {
            tx.execute(
                "UPDATE embedding_shadow_spaces
                 SET state='staging', verified_at=NULL, quality_json=?3, updated_at=?2
                 WHERE model_id=?1",
                params![model_id, now, quality_json],
            )?;
        }
        Ok(())
    })?;

    Ok(ShadowVerifyReport {
        model_id: model_id.to_owned(),
        fingerprint: info.fingerprint,
        dimension: info.dimension,
        chunk_count: live_chunks,
        record_count: live_records,
        expected_chunks: info.expected_chunks,
        expected_records: info.expected_records,
        complete,
        integrity_ok,
        quality_ok,
        quality,
        passed,
        failures,
    })
}

fn mark_model_dirty_in_tx(tx: &Connection, model_id: &str) -> Result<()> {
    if super::super::journal::schema_ready(tx) {
        super::super::journal::delete_cursor(tx, model_id)?;
    }
    if has_embedding_state_table(tx) {
        tx.execute(
            "UPDATE embedding_state SET dirty=dirty+1 WHERE model=?1",
            [model_id],
        )?;
    }
    Ok(())
}

/// Atomically swap a verified shadow space into `embedding_models`/`embeddings` in a single
/// SQLite `BEGIN IMMEDIATE` transaction. Prior active vectors (if any) are retained in
/// `embedding_rollback_spaces` and are never deleted automatically.
pub fn activate_shadow_space(
    c: &Connection,
    expected_fingerprint: &ShadowFingerprint,
    replace_model_id: Option<&str>,
) -> Result<ShadowActivationReport> {
    activate_shadow_space_impl(
        c,
        expected_fingerprint,
        replace_model_id,
        #[cfg(test)]
        ActivationFault::None,
    )
}

#[cfg(test)]
pub(super) fn activate_shadow_space_with_fault(
    c: &Connection,
    expected_fingerprint: &ShadowFingerprint,
    replace_model_id: Option<&str>,
    fault: ActivationFault,
) -> Result<ShadowActivationReport> {
    activate_shadow_space_impl(c, expected_fingerprint, replace_model_id, fault)
}

fn activate_shadow_space_impl(
    c: &Connection,
    expected_fingerprint: &ShadowFingerprint,
    replace_model_id: Option<&str>,
    #[cfg(test)] fault: ActivationFault,
) -> Result<ShadowActivationReport> {
    expected_fingerprint.validate()?;
    let new_id = expected_fingerprint.model_id.as_str();
    let db_path = c.path().unwrap_or("").to_string();
    let t0 = Instant::now();

    let (replaced_model_id, activated_vectors, rollback_vectors_saved) = write_tx(c, |tx| {
        if !table_exists(tx, "embedding_shadow_spaces")? {
            bail!("shadow space '{new_id}' does not exist");
        }
        let info = load_space_row(tx, new_id)?
            .with_context(|| format!("shadow space '{new_id}' does not exist"))?;
        let fp_diffs = info.fingerprint.diff_fields(expected_fingerprint);
        if !fp_diffs.is_empty() {
            bail!(
                "shadow fingerprint mismatch for activation of '{new_id}' on [{}]",
                fp_diffs.join(", ")
            );
        }
        match info.state {
            ShadowState::Verified => {}
            ShadowState::Staging => {
                bail!("shadow space '{new_id}' must pass verify_shadow_space before activation");
            }
            ShadowState::Activated => {
                bail!("shadow space '{new_id}' is already activated");
            }
        }

        let staged_count: i64 = tx.query_row(
            "SELECT count(*) FROM shadow_embeddings WHERE model_id=?1",
            [new_id],
            |r| r.get(0),
        )?;
        let expected_total = (info.expected_chunks + info.expected_records) as i64;
        if staged_count != expected_total {
            bail!(
                "shadow space '{new_id}' count drift before activation: {staged_count} vs expected {expected_total}"
            );
        }

        // The corpus may have mutated in place (same counts) since verification.
        let live_generation = compute_corpus_generation(tx)?;
        if live_generation != info.fingerprint.corpus_generation {
            bail!(
                "shadow space '{new_id}' corpus generation drift before activation: staged {} vs live {live_generation}",
                info.fingerprint.corpus_generation
            );
        }

        #[cfg(test)]
        if fault == ActivationFault::BeforeBackup {
            bail!("injected activation fault: before backup");
        }

        let target_replace: Option<String> = if let Some(explicit) = replace_model_id {
            Some(explicit.to_owned())
        } else {
            let same_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM embedding_models WHERE identity=?1)",
                [new_id],
                |r| r.get(0),
            )?;
            same_exists.then(|| new_id.to_owned())
        };

        let now = now_epoch_secs();
        let mut saved_rollback_vectors = 0usize;
        if let Some(old_id) = target_replace.as_deref() {
            let old_header: Option<(String, String, i64)> = tx
                .query_row(
                    "SELECT manifest, helper_sha256, dimension FROM embedding_models WHERE identity=?1",
                    [old_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((old_manifest, old_helper, old_dim)) = old_header {
                tx.execute(
                    "DELETE FROM embedding_rollback_spaces WHERE model_id=?1",
                    [old_id],
                )?;
                tx.execute(
                    "INSERT INTO embedding_rollback_spaces(
                        model_id, kind, id, signature, vector, replaced_by, dimension, saved_at
                    ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![
                        old_id,
                        ROLLBACK_META_KIND,
                        ROLLBACK_META_ID,
                        old_helper,
                        old_manifest.as_bytes(),
                        new_id,
                        old_dim,
                        now,
                    ],
                )?;
                saved_rollback_vectors = tx.execute(
                    "INSERT INTO embedding_rollback_spaces(
                        model_id, kind, id, signature, vector, replaced_by, dimension, saved_at
                    )
                    SELECT model, kind, id, signature, vector, ?2, 0, ''
                    FROM embeddings WHERE model=?1",
                    params![old_id, new_id],
                )?;
            }
        }

        #[cfg(test)]
        if fault == ActivationFault::AfterBackupBeforeSwap {
            bail!("injected activation fault: after backup before swap");
        }

        if let Some(old_id) = target_replace.as_deref() {
            tx.execute("DELETE FROM embeddings WHERE model=?1", [old_id])?;
            if old_id != new_id {
                tx.execute("DELETE FROM embedding_models WHERE identity=?1", [old_id])?;
            }
            mark_model_dirty_in_tx(tx, old_id)?;
        }

        tx.execute(
            "INSERT OR REPLACE INTO embedding_models(identity, manifest, helper_sha256, dimension)
             VALUES(?1,?2,?3,?4)",
            params![
                new_id,
                info.manifest,
                info.fingerprint.helper_hash,
                info.dimension as i64,
            ],
        )?;
        let inserted = tx.execute(
            "INSERT INTO embeddings(model, kind, id, signature, vector)
             SELECT model_id, kind, id, signature, vector
             FROM shadow_embeddings WHERE model_id=?1",
            [new_id],
        )?;
        tx.execute(
            "UPDATE embedding_shadow_spaces
             SET state='activated', replaces_model_id=?2, updated_at=?3
             WHERE model_id=?1",
            params![new_id, target_replace, now],
        )?;
        mark_model_dirty_in_tx(tx, new_id)?;

        #[cfg(test)]
        if fault == ActivationFault::AfterSwapBeforeCommit {
            bail!("injected activation fault: after swap before commit");
        }

        Ok((target_replace, inserted, saved_rollback_vectors))
    })?;

    invalidate_needs_rebuild_clean(&db_path, new_id);
    if let Some(old_id) = replaced_model_id.as_deref()
        && old_id != new_id
    {
        invalidate_needs_rebuild_clean(&db_path, old_id);
    }

    Ok(ShadowActivationReport {
        activated_model_id: new_id.to_owned(),
        replaced_model_id,
        activated_vectors,
        rollback_vectors_saved,
        activation_us: t0.elapsed().as_micros().min(u64::MAX as u128) as u64,
    })
}

/// Atomically revert an activated shadow space back to its retained prior active vectors.
/// Leaves rollback rows intact until explicit `cleanup_shadow_space`.
pub fn rollback_shadow_space(
    c: &Connection,
    activated_model_id: &str,
) -> Result<ShadowRollbackReport> {
    let db_path = c.path().unwrap_or("").to_string();
    let t0 = Instant::now();

    let (restored_model_id, restored_vectors) = write_tx(c, |tx| {
        if !table_exists(tx, "embedding_shadow_spaces")?
            || !table_exists(tx, "embedding_rollback_spaces")?
        {
            bail!("shadow rollback tables do not exist");
        }
        let info = load_space_row(tx, activated_model_id)?
            .with_context(|| format!("shadow space '{activated_model_id}' does not exist"))?;
        if info.state != ShadowState::Activated {
            bail!("shadow space '{activated_model_id}' is not activated");
        }
        let old_id = info.replaces_model_id.with_context(|| {
            format!("shadow space '{activated_model_id}' has no rollback target")
        })?;

        let meta: Option<(String, Vec<u8>, i64)> = tx
            .query_row(
                "SELECT signature, vector, dimension FROM embedding_rollback_spaces
                 WHERE model_id=?1 AND kind=?2 AND id=?3 AND replaced_by=?4",
                params![
                    old_id,
                    ROLLBACK_META_KIND,
                    ROLLBACK_META_ID,
                    activated_model_id
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (old_helper, old_manifest_bytes, old_dim) = meta.with_context(|| {
            format!(
                "no retained rollback snapshot for model '{old_id}' replaced by '{activated_model_id}'"
            )
        })?;
        let old_manifest = String::from_utf8(old_manifest_bytes)
            .context("rollback manifest metadata is not valid UTF-8")?;

        tx.execute(
            "DELETE FROM embeddings WHERE model=?1",
            [activated_model_id],
        )?;
        if activated_model_id != old_id {
            tx.execute(
                "DELETE FROM embedding_models WHERE identity=?1",
                [activated_model_id],
            )?;
        }

        tx.execute(
            "INSERT OR REPLACE INTO embedding_models(identity, manifest, helper_sha256, dimension)
             VALUES(?1,?2,?3,?4)",
            params![old_id, old_manifest, old_helper, old_dim],
        )?;
        let restored = tx.execute(
            "INSERT INTO embeddings(model, kind, id, signature, vector)
             SELECT model_id, kind, id, signature, vector
             FROM embedding_rollback_spaces
             WHERE model_id=?1 AND kind<>?2 AND replaced_by=?3",
            params![old_id, ROLLBACK_META_KIND, activated_model_id],
        )?;
        let now = now_epoch_secs();
        tx.execute(
            "UPDATE embedding_shadow_spaces
             SET state='verified', replaces_model_id=NULL, updated_at=?2
             WHERE model_id=?1",
            params![activated_model_id, now],
        )?;
        mark_model_dirty_in_tx(tx, activated_model_id)?;
        if activated_model_id != old_id {
            mark_model_dirty_in_tx(tx, &old_id)?;
        }
        Ok((old_id, restored))
    })?;

    invalidate_needs_rebuild_clean(&db_path, activated_model_id);
    if restored_model_id != activated_model_id {
        invalidate_needs_rebuild_clean(&db_path, &restored_model_id);
    }

    Ok(ShadowRollbackReport {
        rolled_back_model_id: activated_model_id.to_owned(),
        restored_model_id,
        restored_vectors,
        rollback_us: t0.elapsed().as_micros().min(u64::MAX as u128) as u64,
    })
}

/// Explicitly remove staged shadow rows and/or retained rollback rows for `model_id`.
/// Never modifies active `embeddings` or `embedding_models`.
pub fn cleanup_shadow_space(
    c: &Connection,
    model_id: &str,
    scope: CleanupScope,
) -> Result<ShadowCleanupReport> {
    if !shadow_tables_present(c)? {
        return Ok(ShadowCleanupReport {
            model_id: model_id.to_owned(),
            shadow_vectors_deleted: 0,
            shadow_spaces_deleted: 0,
            rollback_rows_deleted: 0,
        });
    }
    let (shadow_vectors_deleted, shadow_spaces_deleted, rollback_rows_deleted) =
        write_tx(c, |tx| {
            let mut sv = 0usize;
            let mut ss = 0usize;
            let mut rb = 0usize;
            if matches!(scope, CleanupScope::ShadowOnly | CleanupScope::All) {
                if table_exists(tx, "shadow_embeddings")? {
                    sv = tx.execute(
                        "DELETE FROM shadow_embeddings WHERE model_id=?1",
                        [model_id],
                    )?;
                }
                if table_exists(tx, "embedding_shadow_spaces")? {
                    ss = tx.execute(
                        "DELETE FROM embedding_shadow_spaces WHERE model_id=?1",
                        [model_id],
                    )?;
                }
            }
            if matches!(scope, CleanupScope::RollbackOnly | CleanupScope::All)
                && table_exists(tx, "embedding_rollback_spaces")?
            {
                rb = tx.execute(
                    "DELETE FROM embedding_rollback_spaces WHERE model_id=?1 OR replaced_by=?1",
                    [model_id],
                )?;
            }
            Ok((sv, ss, rb))
        })?;
    Ok(ShadowCleanupReport {
        model_id: model_id.to_owned(),
        shadow_vectors_deleted,
        shadow_spaces_deleted,
        rollback_rows_deleted,
    })
}
