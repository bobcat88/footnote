//! Hybrid search over the stored vectors, model resolution and chunk similarity.
use super::cache::{
    Verified, matrix, matrix_with_fp, verified, verified_with_fp, warm_vector_count,
};
use super::fuse::{Cand, Dense, DenseMeta, OwnedMeta, fuse, seek_sorted_key};
use super::lang::model_z_weights;
use super::pool::query_vectors;
use super::quant::{dot_kernel, dot_query_vnni_kernel, sum_i8_simd_prefix};
use super::{
    ALPHA, MAX_MODELS, POOL, SHORTLIST, chunk_signature_matches, chunk_text, helper_hash, identity,
    read_snapshot, record_signature_matches, scan_limit, stored_helper,
};
use crate::records::{Include, RecallCandidate, RecallCandidates};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Upper bound on eligible set size for `EligibleDirectScan` when the corpus exceeds `scan_limit`.
const DIRECT_SCAN_ABS_OVER_LIMIT_SIMD: usize = 4_096;
const DIRECT_SCAN_ABS_OVER_LIMIT_SCALAR: usize = 8_192;
/// Selectivity ceiling for `EligibleDirectScan` when within `scan_limit`.
const DIRECT_SCAN_MAX_SELECTIVITY_SIMD: f64 = 0.15;
const DIRECT_SCAN_MAX_SELECTIVITY_SCALAR: f64 = 0.35;
/// Extra selectivity headroom per additional embedding model (each skipped row saves `model_count` dot products).
const DIRECT_SCAN_MULTI_MODEL_BONUS: f64 = 0.05;

/// One-switch rollout/rollback control for dense retrieval strategy selection (#734).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum StrategyMode {
    /// Rollback threshold strategy (`scans_every_vector` vs lexical shortlist + RaBitQ).
    LegacyThreshold,
    /// Default adaptive strategy selector using eligible set size, selectivity, SIMD tier, and RaBitQ state.
    #[default]
    Adaptive,
}

impl StrategyMode {
    /// Parses `FOOTNOTE_DENSE_STRATEGY`: `"legacy"` or `"legacy_threshold"` (case-insensitive)
    /// rolls back to `LegacyThreshold`; anything else (or unset) uses `Adaptive`.
    pub(crate) fn from_str_opt(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(v)
                if v.eq_ignore_ascii_case("legacy")
                    || v.eq_ignore_ascii_case("legacy_threshold") =>
            {
                Self::LegacyThreshold
            }
            _ => Self::Adaptive,
        }
    }

    /// Reads `FOOTNOTE_DENSE_STRATEGY` via [`Self::from_str_opt`].
    pub(crate) fn from_env() -> Self {
        Self::from_str_opt(std::env::var("FOOTNOTE_DENSE_STRATEGY").ok().as_deref())
    }
}

/// CPU SIMD tier detected safely with zero `unsafe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CpuSimdCaps {
    Avx512,
    Avx2,
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
    Neon,
    Scalar,
}

impl CpuSimdCaps {
    /// Cached process-wide SIMD capability detection (deterministic and zero-cost after first call).
    pub(crate) fn detect() -> Self {
        static CAPS: std::sync::OnceLock<CpuSimdCaps> = std::sync::OnceLock::new();
        *CAPS.get_or_init(Self::detect_uncached)
    }

    pub(crate) fn detect_uncached() -> Self {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if std::is_x86_feature_detected!("avx512f")
                && std::is_x86_feature_detected!("avx512bw")
                && std::is_x86_feature_detected!("avx512vl")
            {
                return Self::Avx512;
            }
            if std::is_x86_feature_detected!("avx2") {
                return Self::Avx2;
            }
            Self::Scalar
        }
        #[cfg(target_arch = "aarch64")]
        {
            if cfg!(target_feature = "neon") {
                return Self::Neon;
            }
            Self::Scalar
        }
        #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
        {
            Self::Scalar
        }
    }

    #[cfg(test)]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Avx512 => "avx512",
            Self::Avx2 => "avx2",
            Self::Neon => "neon",
            Self::Scalar => "scalar",
        }
    }
}

/// Inputs consumed by [`select_dense_strategy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StrategyInputs {
    pub(crate) total_vectors: usize,
    pub(crate) eligible_count: Option<usize>,
    pub(crate) model_count: usize,
    pub(crate) scan_limit: usize,
    pub(crate) simd: CpuSimdCaps,
    pub(crate) has_rabitq: bool,
}

/// Dense retrieval execution strategy chosen for a query.
///
/// HNSW is explicitly declined in this change (#734) because it requires persistent index migration,
/// incremental build/maintenance overhead, and additional on-disk/resident storage outside scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DenseStrategy {
    EmptySkip,
    EligibleDirectScan,
    ExactInt8Scan,
    LexicalShortlist,
    RabitqRerank,
}

impl DenseStrategy {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::EmptySkip => "empty_skip",
            Self::EligibleDirectScan => "eligible_direct_scan",
            Self::ExactInt8Scan => "exact_int8_scan",
            Self::LexicalShortlist => "lexical_shortlist",
            Self::RabitqRerank => "rabitq_rerank",
        }
    }
}

/// Diagnostic decision returned by [`select_dense_strategy`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct StrategyDecision {
    pub(crate) strategy: DenseStrategy,
    pub(crate) reason: &'static str,
    pub(crate) selectivity: Option<f64>,
    pub(crate) simd: CpuSimdCaps,
}

/// Deterministically select a dense retrieval strategy for `mode` and `inputs`.
pub(crate) fn select_dense_strategy(
    mode: StrategyMode,
    inputs: &StrategyInputs,
) -> StrategyDecision {
    let selectivity = match (inputs.eligible_count, inputs.total_vectors) {
        (Some(0), _) | (Some(_), 0) => Some(0.0),
        (Some(e), t) => Some((e as f64 / t as f64).min(1.0)),
        (None, _) => None,
    };

    if mode == StrategyMode::LegacyThreshold {
        let (strategy, reason) = if inputs.total_vectors <= inputs.scan_limit {
            (
                DenseStrategy::ExactInt8Scan,
                "legacy_threshold_within_scan_limit",
            )
        } else if inputs.has_rabitq {
            (
                DenseStrategy::RabitqRerank,
                "legacy_threshold_over_scan_limit_rabitq",
            )
        } else {
            (
                DenseStrategy::LexicalShortlist,
                "legacy_threshold_over_scan_limit",
            )
        };
        return StrategyDecision {
            strategy,
            reason,
            selectivity,
            simd: inputs.simd,
        };
    }

    if inputs.eligible_count == Some(0) {
        return StrategyDecision {
            strategy: DenseStrategy::EmptySkip,
            reason: "eligible_set_empty",
            selectivity: Some(0.0),
            simd: inputs.simd,
        };
    }
    if inputs.total_vectors == 0 {
        return StrategyDecision {
            strategy: DenseStrategy::EmptySkip,
            reason: "vectors_empty",
            selectivity,
            simd: inputs.simd,
        };
    }

    let is_scalar = inputs.simd == CpuSimdCaps::Scalar;
    let multi_model_bonus = if inputs.model_count > 1 {
        DIRECT_SCAN_MULTI_MODEL_BONUS
    } else {
        0.0
    };
    let max_sel = if is_scalar {
        DIRECT_SCAN_MAX_SELECTIVITY_SCALAR + multi_model_bonus
    } else {
        DIRECT_SCAN_MAX_SELECTIVITY_SIMD + multi_model_bonus
    };
    let abs_over_limit = if is_scalar {
        DIRECT_SCAN_ABS_OVER_LIMIT_SCALAR
    } else {
        DIRECT_SCAN_ABS_OVER_LIMIT_SIMD
    };

    if let (Some(e), Some(sel)) = (inputs.eligible_count, selectivity) {
        if inputs.total_vectors <= inputs.scan_limit {
            if sel <= max_sel {
                return StrategyDecision {
                    strategy: DenseStrategy::EligibleDirectScan,
                    reason: match inputs.simd {
                        CpuSimdCaps::Scalar => "eligible_selective_direct_scan_scalar",
                        CpuSimdCaps::Neon => "eligible_selective_direct_scan_neon",
                        CpuSimdCaps::Avx2 => "eligible_selective_direct_scan_avx2",
                        CpuSimdCaps::Avx512 => "eligible_selective_direct_scan_avx512",
                    },
                    selectivity,
                    simd: inputs.simd,
                };
            }
        } else if e <= abs_over_limit {
            return StrategyDecision {
                strategy: DenseStrategy::EligibleDirectScan,
                reason: "eligible_small_over_scan_limit_direct_scan",
                selectivity,
                simd: inputs.simd,
            };
        }
    }

    if inputs.total_vectors <= inputs.scan_limit {
        let reason = match inputs.simd {
            CpuSimdCaps::Avx512 => "within_scan_limit_exact_int8_avx512",
            CpuSimdCaps::Avx2 => "within_scan_limit_exact_int8_avx2",
            CpuSimdCaps::Neon => "within_scan_limit_exact_int8_neon",
            CpuSimdCaps::Scalar => "within_scan_limit_exact_int8_scalar",
        };
        return StrategyDecision {
            strategy: DenseStrategy::ExactInt8Scan,
            reason,
            selectivity,
            simd: inputs.simd,
        };
    }

    if inputs.has_rabitq {
        StrategyDecision {
            strategy: DenseStrategy::RabitqRerank,
            reason: if is_scalar {
                "over_scan_limit_rabitq_rerank_scalar"
            } else {
                "over_scan_limit_rabitq_rerank"
            },
            selectivity,
            simd: inputs.simd,
        }
    } else {
        StrategyDecision {
            strategy: DenseStrategy::LexicalShortlist,
            reason: if is_scalar {
                "over_scan_limit_lexical_shortlist_scalar"
            } else {
                "over_scan_limit_lexical_shortlist"
            },
            selectivity,
            simd: inputs.simd,
        }
    }
}

/// A model directory with its identity and manifest, as `identity` reads them: `(directory, identity, manifest)`.
/// A request that searches several databases resolves its models once and passes them to each one (`embedded_among`,
/// `search_resolved`), instead of reading every model's manifest twice per database (#217).
pub type ResolvedModel = (PathBuf, String, String);

/// Read `model`'s identity now, refusing links as `identity` does.
pub fn resolve(model: &Path) -> Result<ResolvedModel> {
    let (identity, manifest) = identity(model)?;
    Ok((model.to_path_buf(), identity, manifest))
}

/// Whether this database holds vectors from the model with this identity.
pub(super) fn holds_vectors(c: &Connection, identity: &str) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model=?1)",
        [identity],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false) // a database without the embeddings table has no vectors
}

/// The model directories among `dirs` whose vectors this database holds (same manifest identity), at most three, in the given
/// order: what hybrid search uses when the caller names no model.
pub fn embedded_with(c: &Connection, dirs: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    dirs.into_iter()
        .filter(|d| identity(d).is_ok_and(|(id, _)| holds_vectors(c, &id)))
        .take(MAX_MODELS)
        .collect()
}

/// `embedded_with` for models already resolved: the same models in the same order, without reading any file.
#[must_use]
pub fn embedded_among(c: &Connection, models: &[ResolvedModel]) -> Vec<ResolvedModel> {
    models
        .iter()
        .filter(|(_, id, _)| holds_vectors(c, id))
        .take(MAX_MODELS)
        .cloned()
        .collect()
}

pub(super) fn check_request(q: &str, limit: usize, models: usize) -> Result<()> {
    check_request_with_max(q, limit, 20, models)
}

fn check_request_with_max(q: &str, limit: usize, max_limit: usize, models: usize) -> Result<()> {
    crate::store::check_query_limit(q, limit, max_limit)?;
    if models == 0 || models > MAX_MODELS {
        bail!("give 1 to {MAX_MODELS} embedding models");
    }
    Ok(())
}

pub fn search(
    c: &Connection,
    q: &str,
    limit: usize,
    f: &crate::records::Filters,
    models: &[PathBuf],
) -> Result<Value> {
    check_request(q, limit, models.len())?;
    let models = models
        .iter()
        .map(|m| resolve(m))
        .collect::<Result<Vec<_>>>()?;
    search_resolved(c, q, limit, f, &models)
}

/// Internal/over-fetch hybrid search allowing `limit` up to [`crate::MAX_INTERNAL_LIMIT`].
pub fn search_with_cap(
    c: &Connection,
    q: &str,
    limit: usize,
    f: &crate::records::Filters,
    models: &[PathBuf],
) -> Result<Value> {
    check_request_with_max(q, limit, crate::MAX_INTERNAL_LIMIT, models.len())?;
    let models = models
        .iter()
        .map(|m| resolve(m))
        .collect::<Result<Vec<_>>>()?;
    search_resolved_with_cap(c, q, limit, f, &models)
}

/// [`search_with_cap`] with models already resolved by the caller (`resolve`), avoiding per-request manifest reads
/// on over-fetch paths such as `per_session` diversity filtering.
pub fn search_resolved_with_cap(
    c: &Connection,
    q: &str,
    limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
) -> Result<Value> {
    search_resolved_with_max(c, q, limit, crate::MAX_INTERNAL_LIMIT, f, recipes)
}

/// `search` with models resolved by the caller (`resolve`), so a request over many databases reads each model's files once.
/// The encoder still checks that the model it runs has the resolved identity, so a model replaced since fails the search.
pub fn search_resolved(
    c: &Connection,
    q: &str,
    limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
) -> Result<Value> {
    search_resolved_with_max(c, q, limit, 20, f, recipes)
}

fn search_resolved_with_max(
    c: &Connection,
    q: &str,
    limit: usize,
    max_limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
) -> Result<Value> {
    search_resolved_with_mode(c, q, limit, max_limit, f, recipes, StrategyMode::from_env())
}

fn search_resolved_with_mode(
    c: &Connection,
    q: &str,
    limit: usize,
    max_limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
    mode: StrategyMode,
) -> Result<Value> {
    search_resolved_with_mode_and_limit(c, q, limit, max_limit, f, recipes, mode, scan_limit())
}

#[allow(clippy::too_many_arguments)]
fn search_resolved_with_mode_and_limit(
    c: &Connection,
    q: &str,
    limit: usize,
    max_limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
    mode: StrategyMode,
    limit_cap: usize,
) -> Result<Value> {
    rank_resolved(c, q, limit, max_limit, f, recipes, mode, limit_cap)?.into_json()
}

/// One ranked chunk before formatting.
struct ChunkHit {
    fields: crate::store::HitFields,
    score: f64,
    dense_cos: Option<f64>,
}

/// A ranked hybrid search before formatting.
struct Answer {
    hits: Vec<ChunkHit>,
    records: Vec<Value>,
    strategy: &'static str,
    decision: Option<Value>,
    candidates: usize,
    with_vectors: usize,
    /// Nothing was eligible: no hit list was built, so none is leaned.
    skipped: bool,
}

impl Answer {
    const fn lexical_fallback(&self) -> bool {
        !self.skipped && self.with_vectors == 0
    }

    fn into_json(self) -> Result<Value> {
        let lexical_fallback = self.lexical_fallback();
        let mut fresh = crate::store::FreshnessCache::new();
        let mut results = Vec::with_capacity(self.hits.len());
        for hit in self.hits {
            let mut v = crate::store::cached_hit_fields(hit.fields, false, &mut fresh)?;
            v["fusion_score"] = json!(hit.score);
            if let Some(cos) = hit.dense_cos
                && cos.is_finite()
            {
                v["dense_cosine"] = json!(cos);
            }
            results.push(v);
        }
        if !self.skipped {
            results = crate::store::lean(results);
        }
        let mut out = json!({
            "mode":"hybrid_cc","results":results,"records":self.records,"trust":crate::store::TRUST,
            "strategy":self.strategy,"dense_strategy":self.strategy,
            "candidates":self.candidates,"with_vectors":self.with_vectors,
            "lexical_fallback":lexical_fallback
        });
        if let Some(decision) = self.decision {
            out["strategy_decision"] = decision;
        }
        Ok(out)
    }
}

impl crate::records::Filters {
    /// Like [`crate::semantic::search`], failing when any requested model has zero live vectors in `c` (#1048).
    pub fn hybrid_search_strict(
        &self,
        c: &Connection,
        q: &str,
        limit: usize,
        models: &[PathBuf],
    ) -> Result<Value> {
        check_request(q, limit, models.len())?;
        let recipes = models
            .iter()
            .map(|m| resolve(m))
            .collect::<Result<Vec<_>>>()?;
        require_live_vectors(c, &recipes)?;
        search_resolved(c, q, limit, self, &recipes)
    }

    /// The chunks a hybrid search with these filters would return, in the same order, without building the hit maps (#971).
    pub fn hybrid_recall(
        &self,
        c: &Connection,
        q: &str,
        limit: usize,
        models: &[PathBuf],
    ) -> Result<RecallCandidates> {
        check_request_with_max(q, limit, crate::MAX_INTERNAL_LIMIT, models.len())?;
        let models = models
            .iter()
            .map(|m| resolve(m))
            .collect::<Result<Vec<_>>>()?;
        self.hybrid_recall_resolved(c, q, limit, &models)
    }

    /// [`Self::hybrid_recall`] with models already resolved by the caller (`resolve`).
    pub fn hybrid_recall_resolved(
        &self,
        c: &Connection,
        q: &str,
        limit: usize,
        recipes: &[ResolvedModel],
    ) -> Result<RecallCandidates> {
        recall_resolved(c, q, limit, self, recipes, StrategyMode::from_env())
    }
}

fn recall_resolved(
    c: &Connection,
    q: &str,
    limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
    mode: StrategyMode,
) -> Result<RecallCandidates> {
    let answer = rank_resolved(
        c,
        q,
        limit,
        crate::MAX_INTERNAL_LIMIT,
        f,
        recipes,
        mode,
        scan_limit(),
    )?;
    let dense_strategy = Some(answer.strategy);
    let with_vectors = answer.with_vectors;
    let lexical_fallback = answer.lexical_fallback();
    let hits = answer
        .hits
        .into_iter()
        .map(|hit| RecallCandidate {
            id: hit.fields.id,
            text: hit.fields.text.chars().take(500).collect(),
            fusion_score: Some(hit.score).filter(|score| score.is_finite()),
            dense_cosine: hit.dense_cos.filter(|cos| cos.is_finite()),
        })
        .collect();
    Ok(RecallCandidates {
        mode: "hybrid_cc",
        dense_strategy,
        with_vectors,
        lexical_fallback,
        hits,
    })
}

#[allow(clippy::too_many_arguments)]
fn rank_resolved(
    c: &Connection,
    q: &str,
    limit: usize,
    max_limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
    mode: StrategyMode,
    limit_cap: usize,
) -> Result<Answer> {
    check_request_with_max(q, limit, max_limit, recipes.len())?;
    check_recipes(c, recipes)?;
    let structured = f.has_record_filters();
    let eligible = crate::records::eligible(c, f)?;
    // 1. public chunk visibility (read once so private chunks never leak across any strategy)
    let mut both = None;
    let include = f.include(&mut both);
    let raw = match include {
        Some(Include::Hash(ids)) => Some(ids),
        _ => None,
    };
    let (visible, private) = crate::store::public_chunk_filter(c, raw)?;
    let only = visible.as_ref().map(Include::Hash).or(include);

    if mode == StrategyMode::Adaptive {
        let (total_vectors, has_rabitq) =
            adaptive_total_vectors(c, recipes.iter().map(|r| r.1.as_str()), limit_cap)?;
        let eligible_count =
            adaptive_eligible_count(c, structured, eligible.as_ref(), only, &private)?;
        let simd = CpuSimdCaps::detect();
        let mut decision = select_dense_strategy(
            mode,
            &StrategyInputs {
                total_vectors,
                eligible_count,
                model_count: recipes.len(),
                scan_limit: limit_cap,
                simd,
                has_rabitq,
            },
        );
        if decision.strategy == DenseStrategy::EmptySkip && eligible_count == Some(0) {
            return Ok(Answer {
                hits: Vec::new(),
                records: Vec::new(),
                strategy: decision.strategy.as_str(),
                decision: Some(serde_json::to_value(decision)?),
                candidates: 0,
                with_vectors: 0,
                skipped: true,
            });
        }
        let lex = lexical_shortlist(c, q, f, only, &private)?;
        let qvecs = if decision.strategy == DenseStrategy::EmptySkip {
            Vec::new()
        } else {
            query_vectors(recipes, q)?
        };
        // Built only by the strategies that filter rows: a direct scan starts from the eligible keys.
        let row_filter = || RowFilter::new(structured, eligible.as_ref(), only, &private);
        let z_weights = model_z_weights(recipes, q);
        let (dense, verified) = crate::metrics::timed!(
            "search.vectors",
            (|| -> Result<_> {
                let mut warmed_rabitq = None;
                if decision.strategy == DenseStrategy::LexicalShortlist
                    && let Some(indices) = warm_adaptive_rabitq(c, recipes)
                {
                    let warmed_total = recipes
                        .iter()
                        .filter_map(|(_, id, _)| {
                            super::cache::warm_rabitq_count(c, id).ok().flatten()
                        })
                        .max()
                        .unwrap_or(total_vectors)
                        .max(total_vectors);
                    warmed_rabitq = Some(indices);
                    decision = select_dense_strategy(
                        mode,
                        &StrategyInputs {
                            total_vectors: warmed_total,
                            eligible_count,
                            model_count: recipes.len(),
                            scan_limit: limit_cap,
                            simd,
                            has_rabitq: true,
                        },
                    );
                }
                match decision.strategy {
                    DenseStrategy::EmptySkip => Ok((
                        Dense {
                            meta: DenseMeta::Owned(Box::new(OwnedMeta {
                                keys: Vec::new(),
                                sigs: Vec::new(),
                            })),
                            z: Vec::new(),
                            cos: Vec::new(),
                        },
                        None,
                    )),
                    DenseStrategy::EligibleDirectScan => adaptive_direct_scores(
                        c,
                        recipes,
                        &qvecs,
                        total_vectors <= limit_cap,
                        structured,
                        eligible.as_ref(),
                        only,
                        &private,
                        &z_weights,
                    ),
                    DenseStrategy::ExactInt8Scan => {
                        let filter = row_filter();
                        let keep = |kind: u8, id: i64| filter.keep(kind, id);
                        dense_scores(c, recipes, &qvecs, &lex, true, keep, &z_weights)
                    }
                    DenseStrategy::RabitqRerank => {
                        let filter = row_filter();
                        let keep = |kind: u8, id: i64| filter.keep(kind, id);
                        Ok((
                            if let Some(indices) = warmed_rabitq.as_deref() {
                                Dense::shortlist_weighted_filtered_rabitq(
                                    c, recipes, &qvecs, &lex, &z_weights, &keep, indices,
                                )?
                            } else {
                                Dense::shortlist_weighted_filtered(
                                    c, recipes, &qvecs, &lex, &z_weights, &keep, true,
                                )?
                            },
                            None,
                        ))
                    }
                    DenseStrategy::LexicalShortlist => {
                        let filter = row_filter();
                        let keep = |kind: u8, id: i64| filter.keep(kind, id);
                        Ok((
                            Dense::shortlist_weighted_filtered(
                                c, recipes, &qvecs, &lex, &z_weights, &keep, false,
                            )?,
                            None,
                        ))
                    }
                }
            })()
        )?;
        let wanted = candidate_keys(&lex, &dense);
        let valid = validate_candidates(c, &wanted, verified.as_deref(), |k| {
            dense.get(k).map(|(_, _, sig)| sig)
        })?;
        let (cands, with_vectors) = fusion_candidates(wanted, &valid, &dense, &lex);
        let ranked = fuse(&cands, POOL, ALPHA);
        let (hits, records) = build_answer(c, &ranked, &cands, f, limit)?;
        return Ok(Answer {
            hits,
            records,
            strategy: decision.strategy.as_str(),
            decision: Some(serde_json::to_value(decision)?),
            candidates: cands.len(),
            with_vectors,
            skipped: false,
        });
    }

    // LegacyThreshold: rollback execution path and output shape.
    let lex = lexical_shortlist(c, q, f, only, &private)?;
    // 2. query vectors, one per model (resident helpers; multiple cache misses encode in parallel)
    let qvecs = query_vectors(recipes, q)?;
    // 3. Score every vector only when each model fits. Otherwise rescore lexical and RaBitQ candidates.
    let scan = scans_every_vector(c, recipes.iter().map(|r| r.1.as_str()))?;
    let filter = RowFilter::new(structured, eligible.as_ref(), only, &private);
    let keep = |kind: u8, id: i64| filter.keep(kind, id);
    let z_weights = model_z_weights(recipes, q);
    let (dense, verified) = crate::metrics::timed!(
        "search.vectors",
        dense_scores(c, recipes, &qvecs, &lex, scan, keep, &z_weights)
    )?;
    // 4. candidates: the lexical shortlist plus the best dense entries, each checked against the live source and its signature
    let wanted = candidate_keys(&lex, &dense);
    let valid = validate_candidates(c, &wanted, verified.as_deref(), |k| {
        dense.get(k).map(|(_, _, sig)| sig)
    })?;
    let (cands, with_vectors) = fusion_candidates(wanted, &valid, &dense, &lex);
    let ranked = fuse(&cands, POOL, ALPHA);
    // 5. build the answer: same hit shape as lexical search, de-duplicated by content
    let (hits, records) = build_answer(c, &ranked, &cands, f, limit)?;
    Ok(Answer {
        hits,
        records,
        strategy: if scan {
            "full_dense_scan"
        } else {
            "lexical_shortlist"
        },
        decision: None,
        candidates: cands.len(),
        with_vectors,
        skipped: false,
    })
}

/// Which vector rows a query may rank, asked once per row: the id sets are copied into fast-hash ones for the scan.
struct RowFilter<'a> {
    /// Record filters are set, so only records qualify.
    records_only: bool,
    /// The records that qualify (None: every record).
    records: Option<FxHashSet<i64>>,
    /// The chunks the query ranks within (None: every chunk).
    only: Option<OnlyChunks<'a>>,
    private: FxHashSet<i64>,
}

enum OnlyChunks<'a> {
    Ids(FxHashSet<i64>),
    Packed(Include<'a>),
}

impl<'a> RowFilter<'a> {
    fn new(
        records_only: bool,
        eligible: Option<&HashSet<i64>>,
        only: Option<Include<'a>>,
        private: &HashSet<i64>,
    ) -> Self {
        let fast = |ids: &HashSet<i64>| ids.iter().copied().collect::<FxHashSet<i64>>();
        RowFilter {
            records_only,
            records: eligible.map(fast),
            only: only.map(|only| match only {
                Include::Hash(ids) => OnlyChunks::Ids(fast(ids)),
                Include::Set(_) => OnlyChunks::Packed(only),
            }),
            private: fast(private),
        }
    }

    /// `kind` as in the vector keys: 0 chunk, 1 record.
    #[inline]
    fn keep(&self, kind: u8, id: i64) -> bool {
        if kind == 1 {
            return self.records.as_ref().is_none_or(|ids| ids.contains(&id));
        }
        !self.records_only
            && match &self.only {
                None => true,
                Some(OnlyChunks::Ids(ids)) => ids.contains(&id),
                Some(OnlyChunks::Packed(set)) => set.contains(id),
            }
            && !self.private.contains(&id)
    }
}

/// Bounded vector count across models and whether every model already has a warm RaBitQ index.
/// Never runs an unbounded `COUNT(*)` over a table exceeding `limit`.
fn adaptive_total_vectors<'a>(
    c: &Connection,
    identities: impl Iterator<Item = &'a str>,
    limit: usize,
) -> Result<(usize, bool)> {
    let mut max_count = 0usize;
    let mut all_rabitq = true;
    let mut saw_model = false;
    for identity in identities {
        saw_model = true;
        let warm_rb = super::cache::warm_rabitq_count(c, identity)?;
        if warm_rb.is_none_or(|n| n == 0) {
            all_rabitq = false;
        }
        let count = if let Some(n) = warm_vector_count(c, identity)? {
            n
        } else if let Some(n) = warm_rb {
            n
        } else if exceeds_scan_limit(c, identity, limit)? {
            limit.saturating_add(1)
        } else {
            let exists: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model=?1)",
                [identity],
                |r| r.get(0),
            )?;
            if !exists {
                0
            } else {
                let n: i64 = c.query_row(
                    "SELECT COUNT(*) FROM embeddings WHERE model=?1",
                    [identity],
                    |r| r.get(0),
                )?;
                usize::try_from(n).unwrap_or(0)
            }
        };
        max_count = max_count.max(count);
    }
    Ok((max_count, saw_model && all_rabitq))
}

fn has_live_rabitq_vectors(c: &Connection, identity: &str) -> Result<bool> {
    if !crate::store::table_exists(c, "embeddings").unwrap_or(false) {
        return Ok(false);
    }
    let has_corpus_tables = crate::store::table_exists(c, "chunks").unwrap_or(false)
        && crate::store::table_exists(c, "sources").unwrap_or(false)
        && crate::store::table_exists(c, "records").unwrap_or(false);
    let sql = if has_corpus_tables {
        "SELECT EXISTS(SELECT 1 FROM embeddings e WHERE e.model=?1 AND ((e.kind='chunk' AND EXISTS(SELECT 1 FROM chunks c JOIN sources s ON s.id=c.source_id WHERE c.id=e.id AND s.status='indexed')) OR (e.kind='record' AND EXISTS(SELECT 1 FROM records r WHERE r.id=e.id))))"
    } else {
        "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model=?1)"
    };
    Ok(c.query_row(sql, [identity], |r| r.get(0))?)
}

/// Refuse strict hybrid search unless every requested model holds at least one live vector in `c` (#1048).
fn require_live_vectors(c: &Connection, recipes: &[ResolvedModel]) -> Result<()> {
    if recipes.is_empty() {
        bail!("strict hybrid search requires at least one embedding model");
    }
    for (path, identity, _) in recipes {
        if !has_live_rabitq_vectors(c, identity)? {
            bail!(
                "strict hybrid search requires live vectors for model {}, but found 0; run `footnote rebuild-embeddings --model {}`",
                path.display(),
                path.display()
            );
        }
    }
    Ok(())
}

/// Warm RaBitQ for every model when `Adaptive` exceeds `scan_limit` with a cold cache (#814).
/// Returns `None` if any model has no live vectors or cannot be built, leaving `LexicalShortlist`.
fn warm_adaptive_rabitq(
    c: &Connection,
    recipes: &[ResolvedModel],
) -> Option<Vec<Arc<super::rabitq::RabitqIndex>>> {
    if recipes.is_empty() {
        return None;
    }
    let mut indices = Vec::with_capacity(recipes.len());
    for (_, identity, _) in recipes {
        if !has_live_rabitq_vectors(c, identity).unwrap_or(false) {
            return None;
        }
        let idx = super::cache::rabitq_index(c, identity).ok()?;
        indices.push(idx);
    }
    Some(indices)
}

fn live_record_count(c: &Connection) -> Result<usize> {
    if !crate::store::table_exists(c, "records").unwrap_or(false) {
        return Ok(0);
    }
    let has_any: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM records LIMIT 1)", [], |r| {
        r.get(0)
    })?;
    if !has_any {
        return Ok(0);
    }
    let n: i64 = c.query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0))?;
    Ok(usize::try_from(n).unwrap_or(0))
}

fn adaptive_eligible_count(
    c: &Connection,
    structured: bool,
    eligible: Option<&HashSet<i64>>,
    only: Option<Include<'_>>,
    private: &HashSet<i64>,
) -> Result<Option<usize>> {
    if structured {
        return Ok(Some(eligible.map_or(0, HashSet::len)));
    }
    let Some(chunk_ids) = only else {
        return Ok(None);
    };
    let records = live_record_count(c)?;
    Ok(Some(chunk_ids.len_without(private).saturating_add(records)))
}

#[allow(clippy::too_many_arguments)]
fn adaptive_direct_scores(
    c: &Connection,
    recipes: &[ResolvedModel],
    qvecs: &[Arc<[f32]>],
    within_limit: bool,
    structured: bool,
    eligible: Option<&HashSet<i64>>,
    only: Option<Include<'_>>,
    private: &HashSet<i64>,
    z_weights: &[f64],
) -> Result<(Dense, Option<Arc<Verified>>)> {
    let mut keys: Vec<(u8, i64)> = Vec::new();
    if structured {
        if let Some(ids) = eligible {
            keys.extend(ids.iter().map(|&id| (1, id)));
        }
    } else if let Some(chunk_ids) = only {
        keys.extend(
            chunk_ids
                .iter()
                .filter(|id| !private.contains(id))
                .map(|id| (0, id)),
        );
    }

    if !within_limit {
        if !structured && live_record_count(c)? > 0 {
            let mut stmt = c.prepare_cached("SELECT id FROM records")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                keys.push((1, r.get(0)?));
            }
        }
        keys.sort_unstable();
        keys.dedup();
        return Ok((
            Dense::direct_fetch_weighted(c, recipes, qvecs, keys, z_weights)?,
            None,
        ));
    }

    let snapshot = read_snapshot(c)?;
    let c = snapshot.as_deref().unwrap_or(c);
    let mut mats = Vec::with_capacity(recipes.len());
    let mut fp0 = None;
    for (idx, (_, identity, _)) in recipes.iter().enumerate() {
        let (m, fp) = matrix_with_fp(c, identity)?;
        if idx == 0 {
            fp0 = Some(fp);
        }
        mats.push(m);
    }
    if mats
        .iter()
        .zip(qvecs)
        .any(|(m, qv)| !m.keys.is_empty() && m.dim != qv.len())
    {
        bail!("stored vectors do not match the model's width; rebuild embeddings");
    }
    if !structured {
        let m0_keys = &mats[0].keys;
        let rec_start = m0_keys.partition_point(|&(k, _)| k == 0);
        for &(k, id) in &m0_keys[rec_start..] {
            if k == 1 {
                keys.push((1, id));
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    let v = verified_with_fp(c, &recipes[0].1, &mats[0], fp0)?;
    let dense = Dense::direct_scan_weighted(&mats, qvecs, Some(&v), &keys, z_weights);
    Ok((dense, Some(v)))
}

/// Refuse a model this database has not indexed, or one indexed with another embedding recipe.
fn check_recipes(c: &Connection, recipes: &[ResolvedModel]) -> Result<()> {
    let helper = helper_hash()?;
    for (_, identity, _) in recipes {
        let stored = stored_helper(c, identity)
            .and_then(|stored| {
                stored.ok_or_else(|| anyhow::Error::from(rusqlite::Error::QueryReturnedNoRows))
            })
            .context("model not indexed; run rebuild-embeddings explicitly")?;
        if stored != helper {
            bail!("embedding recipe changed; run rebuild-embeddings");
        }
    }
    Ok(())
}

/// Lexical scores keyed by `(kind, id)`: chunks (kind 0, none when the filters target records) and records (kind 1).
fn lexical_shortlist(
    c: &Connection,
    q: &str,
    f: &crate::records::Filters,
    only: Option<Include<'_>>,
    private: &HashSet<i64>,
) -> Result<FxHashMap<(u8, i64), f64>> {
    let chunk_lex: Vec<(i64, f64)> = if f.has_record_filters() {
        vec![]
    } else {
        crate::metrics::timed!(
            "search.keywords",
            crate::store::filtered_lexical_chunks(c, q, SHORTLIST, only, Some(private))
        )?
    };
    let record_lex = crate::records::lexical_hits(c, &crate::store::match_expr(q), POOL, f)?;
    let mut lex: FxHashMap<(u8, i64), f64> =
        FxHashMap::with_capacity_and_hasher(chunk_lex.len() + record_lex.len(), Default::default());
    for (id, s) in &chunk_lex {
        lex.insert((0, *id), *s);
    }
    for (id, s) in &record_lex {
        lex.insert((1, *id), *s);
    }
    Ok(lex)
}

/// Model sizes can diverge after a partial rebuild. Stop at the first one over the configured limit.
pub(super) fn scans_every_vector<'a>(
    c: &Connection,
    identities: impl Iterator<Item = &'a str>,
) -> Result<bool> {
    let limit = scan_limit();
    for identity in identities {
        if !scans_within(c, identity, limit)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn scans_within(c: &Connection, identity: &str, limit: usize) -> Result<bool> {
    if let Some(count) = warm_vector_count(c, identity)? {
        return Ok(count <= limit);
    }
    if let Some(count) = super::cache::warm_rabitq_count(c, identity)? {
        return Ok(count <= limit);
    }
    Ok(!exceeds_scan_limit(c, identity, limit)?)
}

/// Whether `identity` holds more than `limit` vectors, by stepping over `limit` index entries.
fn exceeds_scan_limit(c: &Connection, identity: &str, limit: usize) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model=?1 LIMIT 1 OFFSET ?2)",
        params![identity, limit as i64],
        |r| r.get(0),
    )?)
}

/// Dense scores, by a full scan of a snapshot (with the verified set the scan relies on) or over the lexical shortlist.
fn dense_scores(
    c: &Connection,
    recipes: &[ResolvedModel],
    qvecs: &[Arc<[f32]>],
    lex: &FxHashMap<(u8, i64), f64>,
    scan: bool,
    keep: impl Fn(u8, i64) -> bool,
    z_weights: &[f64],
) -> Result<(Dense, Option<Arc<Verified>>)> {
    if !scan {
        return Ok((
            Dense::shortlist_weighted_filtered(c, recipes, qvecs, lex, z_weights, &keep, true)?,
            None,
        ));
    }
    let snapshot = read_snapshot(c)?;
    let c = snapshot.as_deref().unwrap_or(c);
    let mut mats = Vec::with_capacity(recipes.len());
    let mut fp0 = None;
    for (idx, (_, identity, _)) in recipes.iter().enumerate() {
        let (m, fp) = matrix_with_fp(c, identity)?;
        if idx == 0 {
            fp0 = Some(fp);
        }
        mats.push(m);
    }
    if mats
        .iter()
        .zip(qvecs)
        .any(|(m, qv)| !m.keys.is_empty() && m.dim != qv.len())
    {
        bail!("stored vectors do not match the model's width; rebuild embeddings");
    }
    // Liveness and signatures are checked once per corpus state, not per candidate per search (#670).
    let v = verified_with_fp(c, &recipes[0].1, &mats[0], fp0)?;
    let dense = Dense::scan_weighted(&mats, qvecs, Some(&v), keep, z_weights);
    Ok((dense, Some(v)))
}

/// The keys to validate, sorted: the best lexical entries plus the best dense ones.
/// Only the best lexical entries can reach the fusion (it keeps the top POOL by score); twice that many are checked so that
/// entries dropped as stale or deleted are replaced by the next ones. Validating the whole shortlist cost one query and one hash each.
fn candidate_keys(lex: &FxHashMap<(u8, i64), f64>, dense: &Dense) -> Vec<(u8, i64)> {
    let mut lex_order: Vec<((u8, i64), f64)> = lex.iter().map(|(k, v)| (*k, *v)).collect();
    // The keys are unique, so score then key is a total order and the selected set is the one a full sort would take.
    if lex_order.len() > 2 * POOL {
        lex_order
            .select_nth_unstable_by(2 * POOL - 1, |a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        lex_order.truncate(2 * POOL);
    }
    let best_dense = dense.top(POOL);
    let mut wanted: Vec<(u8, i64)> = Vec::with_capacity(lex_order.len() + best_dense.len());
    wanted.extend(lex_order.iter().map(|(k, _)| *k));
    wanted.extend(best_dense);
    wanted.sort_unstable();
    wanted.dedup();
    wanted
}

/// What candidate validation keeps: the live chunk ids, the live record ids, and the
/// `(kind, id)` keys whose stored vector no longer matches the live row (the row stays a candidate, without its vector).
struct Validated {
    chunks: FxHashSet<i64>,
    records: FxHashSet<i64>,
    stale: FxHashSet<(u8, i64)>,
}

/// Check each wanted key against the live chunk or record. With a verified set (full scan), an id it lacks is dropped and the
/// set vouches for the signatures; without one, the vector signature `sig` gives is compared with the live row.
fn validate_candidates<'d>(
    c: &Connection,
    wanted: &[(u8, i64)],
    verified: Option<&Verified>,
    sig: impl Fn(&(u8, i64)) -> Option<&'d str>,
) -> Result<Validated> {
    let ids = |kind: u8| -> Vec<i64> {
        wanted
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, id)| *id)
            .collect()
    };
    let chunk_ids = ids(0);
    let record_ids = ids(1);
    if let Some(v) = verified {
        return Ok(Validated {
            chunks: chunk_ids
                .into_iter()
                .filter(|id| v.chunks.contains(id))
                .collect(),
            records: record_ids
                .into_iter()
                .filter(|id| v.records.contains(id))
                .collect(),
            stale: FxHashSet::default(),
        });
    }
    let mut stale = FxHashSet::default();
    let public = crate::store::public_chunk_sql();
    let chunk_sql = format!(
        "SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM (SELECT DISTINCT value FROM json_each(?1)) j CROSS JOIN chunks c ON c.id=j.value JOIN sources s ON s.id=c.source_id WHERE {public} AND s.status='indexed'"
    );
    let mut chunks = FxHashSet::with_capacity_and_hasher(chunk_ids.len(), Default::default());
    if !chunk_ids.is_empty() {
        let mut stmt = c.prepare_cached(&chunk_sql)?;
        let mut rows = stmt.query([serde_json::to_string(&chunk_ids)?])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            if let Some(s) = sig(&(0, id)) {
                let sha = r.get_ref(1)?.as_str()?;
                let revision: i64 = r.get(2)?;
                let heading = r.get_ref(3)?.as_str()?;
                let text = r.get_ref(4)?.as_str()?;
                if !chunk_signature_matches(s, &chunk_text(heading, text), sha, revision) {
                    stale.insert((0, id));
                }
            }
            chunks.insert(id);
        }
    }
    let mut records = FxHashSet::with_capacity_and_hasher(record_ids.len(), Default::default());
    if !record_ids.is_empty() {
        let mut stmt = c.prepare_cached(
            "SELECT id,payload_sha256,revision FROM records WHERE id IN (SELECT value FROM json_each(?1))",
        )?;
        let mut rows = stmt.query([serde_json::to_string(&record_ids)?])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            if let Some(s) = sig(&(1, id)) {
                let sha = r.get_ref(1)?.as_str()?;
                let revision: i64 = r.get(2)?;
                if !record_signature_matches(s, sha, revision) {
                    stale.insert((1, id));
                }
            }
            records.insert(id);
        }
    }
    Ok(Validated {
        chunks,
        records,
        stale,
    })
}

/// Fusion candidates for the wanted keys still live, with their lexical score and their dense score unless the vector is
/// stale, and how many have a dense score.
fn fusion_candidates(
    wanted: Vec<(u8, i64)>,
    valid: &Validated,
    dense: &Dense,
    lex: &FxHashMap<(u8, i64), f64>,
) -> (Vec<Cand>, usize) {
    let mut cands: Vec<Cand> = Vec::with_capacity(wanted.len());
    let mut with_vectors = 0usize;
    for (kind, id) in wanted {
        if (kind == 0 && !valid.chunks.contains(&id)) || (kind == 1 && !valid.records.contains(&id))
        {
            continue;
        }
        let d_entry = dense
            .get(&(kind, id))
            .filter(|_| !valid.stale.contains(&(kind, id)))
            .map(|(z, cos, _)| (z, cos));
        let d = d_entry.map(|(b, _)| b);
        let d_cos = d_entry.map(|(_, c)| c);
        with_vectors += usize::from(d.is_some());
        cands.push(Cand {
            kind,
            id,
            lex: lex.get(&(kind, id)).copied(),
            dense: d,
            dense_cos: d_cos,
        });
    }
    (cands, with_vectors)
}

/// The chunk hits and records of the ranked candidates, up to `limit` together: chunks de-duplicated by content and capped
/// per source, each with its fusion score and its dense cosine when there is one.
fn build_answer(
    c: &Connection,
    ranked: &[(usize, f64)],
    cands: &[Cand],
    f: &crate::records::Filters,
    limit: usize,
) -> Result<(Vec<ChunkHit>, Vec<Value>)> {
    let record_ids: Vec<i64> = ranked
        .iter()
        .filter(|(i, _)| cands[*i].kind == 1)
        .take(limit)
        .map(|(i, _)| cands[*i].id)
        .collect();
    let mut record_map = crate::records::get_batch(c, &record_ids)?;

    let mut results = Vec::new();
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut cap = crate::store::PerSource::new(f.per_source);
    let mut hits: HashMap<i64, crate::store::HitFields> = HashMap::new();
    let mut hydrated_up_to = 0usize;

    for (pos, (i, score)) in ranked.iter().enumerate() {
        if results.len() + records.len() >= limit {
            break;
        }
        let cand = &cands[*i];
        if cand.kind == 1 {
            let Some(mut v) = record_map.remove(&cand.id) else {
                continue;
            };
            v["fusion_score"] = json!(score);
            if let Some(c) = cand.dense_cos
                && c.is_finite()
            {
                v["dense_cosine"] = json!(c);
            }
            records.push(v);
        } else {
            if pos >= hydrated_up_to {
                let remaining = limit - (results.len() + records.len());
                let batch_size = (remaining * 2).max(16);
                let mut batch_ids = Vec::with_capacity(batch_size);
                let mut end = pos;
                while end < ranked.len() && batch_ids.len() < batch_size {
                    let c_cand = &cands[ranked[end].0];
                    if c_cand.kind == 0 {
                        batch_ids.push(c_cand.id);
                    }
                    end += 1;
                }
                hydrated_up_to = end;
                hits.extend(crate::store::fetch_hits_by_ids(c, &batch_ids, false)?);
            }
            let Some(fields) = hits.remove(&cand.id) else {
                continue;
            };
            let key = (
                fields.sha.clone(),
                fields.heading.clone(),
                fields.page,
                fields.line,
                fields.text.clone(),
            );
            if !seen.insert(key) || !cap.allow(&fields.path) {
                continue;
            }
            results.push(ChunkHit {
                fields,
                score: *score,
                dense_cos: cand.dense_cos,
            });
        }
    }
    Ok((results, records))
}

/// Mean dense cosine similarity between each chunk in `targets` and each chunk in `candidates`,
/// using the stored int8 vectors of `model_identities` (which must all be live and match in signature).
///
/// Only candidates with mean cosine strictly greater than `min_cosine` are returned, up to `limit` per
/// target, ordered by descending cosine then descending chunk id. Returns an empty map when embeddings
/// are absent or exceed `scan_limit()`.
pub fn similar_chunks(
    c: &Connection,
    model_identities: &[String],
    targets: &[i64],
    candidates: &HashSet<i64>,
    min_cosine: f64,
    limit: usize,
) -> Result<HashMap<i64, Vec<(i64, f64)>>> {
    if model_identities.is_empty() || targets.is_empty() || candidates.is_empty() || limit == 0 {
        return Ok(HashMap::new());
    }
    let snapshot = read_snapshot(c)?;
    let c = snapshot.as_deref().unwrap_or(c);
    if !scans_every_vector(c, model_identities.iter().map(String::as_str))? {
        return Ok(HashMap::new());
    }
    let mut mats = Vec::with_capacity(model_identities.len());
    let mut fp0 = None;
    for (idx, id) in model_identities.iter().enumerate() {
        if idx == 0 {
            let (m, fp) = matrix_with_fp(c, id)?;
            fp0 = Some(fp);
            mats.push(m);
        } else {
            mats.push(matrix(c, id)?);
        }
    }
    if mats.iter().any(|m| m.keys.is_empty() || m.dim == 0) {
        return Ok(HashMap::new());
    }
    let v = match fp0 {
        Some(fp) => verified_with_fp(c, &model_identities[0], &mats[0], Some(fp))?,
        None => verified(c, &model_identities[0], &mats[0])?,
    };
    let m0 = &mats[0];
    let n_models = mats.len();

    let mut cand_ids: Vec<i64> = candidates.iter().copied().collect();
    cand_ids.sort_unstable();

    let inv_models = 1.0 / (n_models as f64);
    let vnni = dot_query_vnni_kernel();
    let dot = dot_kernel();
    let mut out: HashMap<i64, Vec<(i64, f64)>> = HashMap::new();

    if n_models <= MAX_MODELS {
        let mut cursors = [0usize; MAX_MODELS];
        let mut cand_rows: Vec<(i64, [usize; MAX_MODELS])> = Vec::with_capacity(cand_ids.len());
        'cand_inline: for cid in cand_ids {
            let key = (0u8, cid);
            let Some(i0) = seek_sorted_key(&m0.keys, &mut cursors[0], key) else {
                continue;
            };
            if !v.current[i0] {
                continue;
            }
            let sig0 = &m0.sigs[i0];
            let mut indices = [0usize; MAX_MODELS];
            indices[0] = i0;
            for (mi, m) in mats.iter().enumerate().skip(1) {
                let Some(j) = seek_sorted_key(&m.keys, &mut cursors[mi], key) else {
                    continue 'cand_inline;
                };
                if m.sigs[j] != *sig0 {
                    continue 'cand_inline;
                }
                indices[mi] = j;
            }
            cand_rows.push((cid, indices));
        }
        if cand_rows.is_empty() {
            return Ok(HashMap::new());
        }

        let mut t_sums = [0i32; MAX_MODELS];
        'target_inline: for &tid in targets {
            let key = (0u8, tid);
            let Ok(i0) = m0.keys.binary_search(&key) else {
                continue;
            };
            if !v.current[i0] {
                continue;
            }
            let sig0 = &m0.sigs[i0];
            let mut t_idx = [0usize; MAX_MODELS];
            t_idx[0] = i0;
            for (mi, m) in mats.iter().enumerate().skip(1) {
                let Ok(j) = m.keys.binary_search(&key) else {
                    continue 'target_inline;
                };
                if m.sigs[j] != *sig0 {
                    continue 'target_inline;
                }
                t_idx[mi] = j;
            }
            if vnni.is_some() {
                for (mi, m) in mats.iter().enumerate() {
                    let ti = t_idx[mi];
                    t_sums[mi] = sum_i8_simd_prefix(&m.q[ti * m.dim..(ti + 1) * m.dim]);
                }
            }
            let mut hits: Vec<(i64, f64)> = Vec::new();
            for &(cid, c_idx) in &cand_rows {
                if cid == tid {
                    continue;
                }
                let mut sum = 0.0f64;
                for (mi, m) in mats.iter().enumerate() {
                    let ti = t_idx[mi];
                    let ci = c_idx[mi];
                    let t_row = &m.q[ti * m.dim..(ti + 1) * m.dim];
                    let c_row = &m.q[ci * m.dim..(ci + 1) * m.dim];
                    let raw = match vnni {
                        Some(f) => f(c_row, t_row, t_sums[mi]),
                        None => dot(c_row, t_row),
                    };
                    let cos =
                        ((raw as f64) * (m.scale[ti] as f64 * m.scale[ci] as f64)).clamp(-1.0, 1.0);
                    sum += cos;
                }
                let mean = sum * inv_models;
                if mean > min_cosine {
                    hits.push((cid, mean));
                }
            }
            if !hits.is_empty() {
                super::fuse::top_sorted(&mut hits, limit, |a, b| {
                    b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0))
                });
                out.insert(tid, hits);
            }
        }
        return Ok(out);
    }

    // Fallback for callers passing more than `MAX_MODELS` identities: flat index slab (no per-candidate Vec).
    let mut cursors = vec![0usize; n_models];
    let mut cand_kept: Vec<i64> = Vec::with_capacity(cand_ids.len());
    let mut cand_indices: Vec<usize> = Vec::with_capacity(cand_ids.len() * n_models);
    let mut row_buf = vec![0usize; n_models];
    'cand_flat: for cid in cand_ids {
        let key = (0u8, cid);
        let Some(i0) = seek_sorted_key(&m0.keys, &mut cursors[0], key) else {
            continue;
        };
        if !v.current[i0] {
            continue;
        }
        let sig0 = &m0.sigs[i0];
        row_buf[0] = i0;
        for (mi, m) in mats.iter().enumerate().skip(1) {
            let Some(j) = seek_sorted_key(&m.keys, &mut cursors[mi], key) else {
                continue 'cand_flat;
            };
            if m.sigs[j] != *sig0 {
                continue 'cand_flat;
            }
            row_buf[mi] = j;
        }
        cand_kept.push(cid);
        cand_indices.extend_from_slice(&row_buf);
    }
    if cand_kept.is_empty() {
        return Ok(HashMap::new());
    }

    let mut t_sums = vec![0i32; n_models];
    'target_flat: for &tid in targets {
        let key = (0u8, tid);
        let Ok(i0) = m0.keys.binary_search(&key) else {
            continue;
        };
        if !v.current[i0] {
            continue;
        }
        let sig0 = &m0.sigs[i0];
        row_buf[0] = i0;
        for (mi, m) in mats.iter().enumerate().skip(1) {
            let Ok(j) = m.keys.binary_search(&key) else {
                continue 'target_flat;
            };
            if m.sigs[j] != *sig0 {
                continue 'target_flat;
            }
            row_buf[mi] = j;
        }
        if vnni.is_some() {
            for (mi, m) in mats.iter().enumerate() {
                let ti = row_buf[mi];
                t_sums[mi] = sum_i8_simd_prefix(&m.q[ti * m.dim..(ti + 1) * m.dim]);
            }
        }
        let mut hits: Vec<(i64, f64)> = Vec::new();
        for (row_i, &cid) in cand_kept.iter().enumerate() {
            if cid == tid {
                continue;
            }
            let c_idx = &cand_indices[row_i * n_models..(row_i + 1) * n_models];
            let mut sum = 0.0f64;
            for (mi, m) in mats.iter().enumerate() {
                let ti = row_buf[mi];
                let ci = c_idx[mi];
                let t_row = &m.q[ti * m.dim..(ti + 1) * m.dim];
                let c_row = &m.q[ci * m.dim..(ci + 1) * m.dim];
                let raw = match vnni {
                    Some(f) => f(c_row, t_row, t_sums[mi]),
                    None => dot(c_row, t_row),
                };
                let cos =
                    ((raw as f64) * (m.scale[ti] as f64 * m.scale[ci] as f64)).clamp(-1.0, 1.0);
                sum += cos;
            }
            let mean = sum * inv_models;
            if mean > min_cosine {
                hits.push((cid, mean));
            }
        }
        if !hits.is_empty() {
            super::fuse::top_sorted(&mut hits, limit, |a, b| {
                b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0))
            });
            out.insert(tid, hits);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::cache::matrix;
    use crate::semantic::pool::encode;
    use crate::semantic::quant::{dot_q, quantize};
    use crate::semantic::resident_tests::{corpus, ids};
    use crate::semantic::{
        DIM, IDENTITY_READS, MIGRATION, chunk_vector_signature, identity, quantize_vector,
        record_signature,
    };
    use rusqlite::{Connection, params};
    use serde_json::Value;
    use std::collections::HashSet;
    use std::path::PathBuf;

    /// The keys a full sort of the shortlist would pick, with ties across the cut.
    #[test]
    fn candidate_keys_match_the_full_sort_reference() {
        for n in [0i64, 1, 199, 200, 201, 1100] {
            let lex: FxHashMap<(u8, i64), f64> = (0..n)
                .map(|i| (((i % 2) as u8, i), (i * 7919 % 13) as f64))
                .collect();
            let dense_keys: Vec<(u8, i64)> = (0..300).map(|i| (0, i * 5)).collect();
            let dense = Dense {
                z: (0..300).map(|i| (i * 31 % 17) as f32).collect(),
                cos: vec![0.0; 300],
                meta: DenseMeta::Owned(Box::new(OwnedMeta {
                    sigs: vec!["".into(); 300],
                    keys: dense_keys,
                })),
            };
            let mut order: Vec<_> = lex.iter().map(|(k, v)| (*k, *v)).collect();
            order.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            let mut want: Vec<_> = order.iter().take(2 * POOL).map(|(k, _)| *k).collect();
            want.extend(dense.top(POOL));
            want.sort();
            want.dedup();
            assert_eq!(candidate_keys(&lex, &dense), want, "{n} lexical hits");
        }
    }

    #[test]
    fn row_filter_keeps_what_the_id_sets_allow() {
        let some = HashSet::from([1, 2, 3]);
        let private = HashSet::from([2]);
        let packed = Arc::new(crate::IdSet::new(&some));
        for only in [
            None,
            Some(Include::Hash(&some)),
            Some(Include::Set(&packed)),
        ] {
            for (structured, eligible) in [(false, None), (true, Some(&some)), (true, None)] {
                let filter = RowFilter::new(structured, eligible, only, &private);
                for id in 0..6 {
                    let chunk = !structured
                        && only.is_none_or(|o| o.contains(id))
                        && !private.contains(&id);
                    assert_eq!(filter.keep(0, id), chunk);
                    assert_eq!(filter.keep(1, id), eligible.is_none_or(|e| e.contains(&id)));
                }
            }
        }
    }

    /// #152: requests on two models at once (one lock per model) give exactly the vectors sequential calls give.
    #[test]
    fn concurrent_queries_on_two_models_match_sequential_ones() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models");
        let models = [root.join("minilm"), root.join("e5-small")];
        if models.iter().any(|m| !m.join("manifest.json").is_file()) {
            return; // models are not in a fresh checkout; the root crate's tests cover the CLI path
        }
        let texts = vec!["checkpoint latency and concurrent readers".to_string()];
        let want: Vec<Vec<f32>> = models
            .iter()
            .map(|m| encode(m, &texts, "query").unwrap().vectors.row(0).to_vec())
            .collect();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let (m, t) = (models[i % 2].clone(), texts.clone());
                std::thread::spawn(move || {
                    (
                        i % 2,
                        (0..5)
                            .map(|_| encode(&m, &t, "query").unwrap().vectors.row(0).to_vec())
                            .collect::<Vec<_>>(),
                    )
                })
            })
            .collect();
        for t in threads {
            let (which, got) = t.join().unwrap();
            assert!(
                got.iter().all(|v| *v == want[which]),
                "model {which} gave a different vector under concurrency"
            );
        }
    }

    #[test]
    fn a_model_takes_its_width_from_its_vectors_and_mixed_widths_are_refused() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("k.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute("INSERT INTO embedding_models VALUES('m','{}','h',768)", [])
            .unwrap();
        let unit =
            |dim: usize| -> Vec<f64> { (0..dim).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect() };
        c.execute(
            "INSERT INTO embeddings VALUES('m','chunk',1,'sig',?1)",
            params![quantize(&unit(768))],
        )
        .unwrap();
        assert_eq!(matrix(&c, "m").unwrap().dim, 768);
        assert!((dot_q(&quantize(&unit(768)), &unit(768)).unwrap() - 1.0).abs() < 1e-3);
        assert!(
            dot_q(&quantize(&unit(768)), &unit(384)).is_err(),
            "a query of another width is refused"
        );
        c.execute(
            "INSERT INTO embeddings VALUES('m','chunk',2,'sig',?1)",
            params![quantize(&unit(384))],
        )
        .unwrap();
        assert!(matrix(&c, "m").is_err(), "one model, two widths: refused");
    }

    /// #217: a request over many databases that resolves its model once reads the model's manifest once, where picking and
    /// searching each database by model path read it twice per database; every database answers the same.
    #[test]
    fn a_model_resolved_once_is_read_once_for_every_database_with_the_same_answers() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let dbs: Vec<Connection> = (0..3)
            .map(|i| {
                let dir = t.path().join(format!("c{i}"));
                std::fs::create_dir(&dir).unwrap();
                corpus(&dir, 4 + i).0
            })
            .collect();
        // Every corpus folder holds the same manifest, so one model folder has the identity of all three.
        let model = t.path().join("c0").join("model");
        let reads = || IDENTITY_READS.with(std::cell::Cell::get);
        let filters = crate::records::Filters::default();

        let start = reads();
        let by_path: Vec<Value> = dbs
            .iter()
            .map(|c| {
                let models = embedded_with(c, [model.clone()]);
                search(c, "alpha", 20, &filters, &models).unwrap()
            })
            .collect();
        assert_eq!(reads() - start, 2 * 3, "by path: twice per database");

        let start = reads();
        let resolved = [resolve(&model).unwrap()];
        let once: Vec<Value> = dbs
            .iter()
            .map(|c| {
                let models = embedded_among(c, &resolved);
                search_resolved(c, "alpha", 20, &filters, &models).unwrap()
            })
            .collect();
        assert_eq!(reads() - start, 1, "resolved: once for the whole request");

        for (a, b) in by_path.iter().zip(&once) {
            assert_eq!(a["results"], b["results"]);
            assert_eq!(a["strategy"], b["strategy"]);
        }
        assert_eq!(ids(&once[2]).len(), 6, "{}", once[2]);
    }

    /// #484: a semantic search reads the private chunk ids once (no clean embedding state, so the cache
    /// check adds no read of its own), with or without an include-list, and never returns a private chunk.
    #[test]
    fn search_resolved_reads_personal_chunk_ids_once_and_hides_private_chunks() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 4);
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(2,'fact','personal','2026-01-01')",
            [],
        )
        .unwrap();
        let models = [resolve(&model).unwrap()];
        let mut filters = crate::records::Filters::default();
        crate::store::reset_personal_chunk_ids_calls();
        let all = search_resolved(&c, "alpha", 20, &filters, &models).unwrap();
        assert_eq!(crate::store::personal_chunk_ids_calls(), 1, "only: None");
        let mut got = ids(&all);
        got.sort_unstable();
        assert_eq!(got, vec![1, 3, 4], "{all}");

        filters.only = Some([1, 2, 3, 4].into_iter().collect());
        crate::store::reset_personal_chunk_ids_calls();
        let only = search_resolved(&c, "alpha", 20, &filters, &models).unwrap();
        assert_eq!(crate::store::personal_chunk_ids_calls(), 1, "only: Some");
        assert_eq!(only["results"], all["results"]);

        // A shared include-set and the typed path return the same ranking as the JSON search over the raw list (#971).
        let ids = filters.only.take().unwrap();
        filters.only_set = Some(Arc::new(crate::IdSet::new(&ids)));
        for mode in [StrategyMode::Adaptive, StrategyMode::LegacyThreshold] {
            let shared =
                search_resolved_with_mode(&c, "alpha", 20, 20, &filters, &models, mode).unwrap();
            assert_eq!(shared["results"], all["results"], "{mode:?}");
            let typed = recall_resolved(&c, "alpha", 20, &filters, &models, mode).unwrap();
            let expected: Vec<RecallCandidate> = shared["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| RecallCandidate {
                    id: h["id"].as_i64().unwrap(),
                    text: h["text"].as_str().unwrap().to_string(),
                    fusion_score: h["fusion_score"].as_f64(),
                    dense_cosine: h["dense_cosine"].as_f64(),
                })
                .collect();
            assert_eq!(typed.mode, "hybrid_cc");
            assert_eq!(typed.hits, expected, "{mode:?}");
        }
    }

    #[test]
    fn search_resolved_with_cap_and_hybrid_recall_resolved_match_path_paths_without_identity_reads()
    {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 30);
        let filters = crate::records::Filters::default();
        let reads = || IDENTITY_READS.with(std::cell::Cell::get);

        let resolved = [resolve(&model).unwrap()];
        let before_by_path = reads();
        let expected_search =
            search_with_cap(&c, "alpha", 30, &filters, std::slice::from_ref(&model)).unwrap();
        let expected_recall = filters
            .hybrid_recall(&c, "alpha", 30, std::slice::from_ref(&model))
            .unwrap();
        assert_eq!(
            reads() - before_by_path,
            2,
            "path-based over-fetch reads identity once per call"
        );

        let before_resolved = reads();
        let actual_search = search_resolved_with_cap(&c, "alpha", 30, &filters, &resolved).unwrap();
        let actual_recall = filters
            .hybrid_recall_resolved(&c, "alpha", 30, &resolved)
            .unwrap();
        assert_eq!(
            reads() - before_resolved,
            0,
            "resolved over-fetch must read zero model manifests from disk"
        );

        assert_eq!(actual_search["results"], expected_search["results"]);
        assert_eq!(actual_search["strategy"], expected_search["strategy"]);
        assert_eq!(ids(&actual_search).len(), 30);
        assert_eq!(actual_recall, expected_recall);
        assert_eq!(actual_recall.hits.len(), 30);

        // Regular search_resolved still rejects > 20, while *_with_cap and hybrid_recall_resolved reject > MAX_INTERNAL_LIMIT.
        assert!(search_resolved(&c, "alpha", 30, &filters, &resolved).is_err());
        assert!(
            search_resolved_with_cap(
                &c,
                "alpha",
                crate::MAX_INTERNAL_LIMIT + 1,
                &filters,
                &resolved,
            )
            .is_err()
        );
        assert!(
            filters
                .hybrid_recall_resolved(&c, "alpha", crate::MAX_INTERNAL_LIMIT + 1, &resolved)
                .is_err()
        );
    }

    /// `embedded_among` picks what `embedded_with` picks (a folder that cannot be read is left out by both), from identities
    /// already read: removing the model's files afterwards changes `embedded_with`'s answer, not its own.
    #[test]
    fn embedded_among_picks_what_embedded_with_picks_without_reading_files() {
        let t = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let d = t.path().join(name);
            std::fs::create_dir(&d).unwrap();
            std::fs::write(
                d.join("manifest.json"),
                format!(r#"{{"runtime":"onnx","name":"{name}"}}"#),
            )
            .unwrap();
            d
        };
        let (a, b) = (folder("a"), folder("b"));
        let dirs = vec![a, t.path().join("gone"), b.clone()];
        let c = crate::store::open(&t.path().join("x.db"), true).unwrap();
        let (id_b, manifest_b) = identity(&b).unwrap();
        c.execute(
            "INSERT INTO embedding_models VALUES(?1,?2,'h',384)",
            params![id_b, manifest_b],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',1,'sig',X'00')",
            [&id_b],
        )
        .unwrap();
        let resolved: Vec<ResolvedModel> = dirs.iter().filter_map(|d| resolve(d).ok()).collect();
        assert_eq!(resolved.len(), 2, "the missing folder is left out");
        let among: Vec<PathBuf> = embedded_among(&c, &resolved)
            .into_iter()
            .map(|m| m.0)
            .collect();
        assert_eq!(among, embedded_with(&c, dirs.clone()));
        assert_eq!(among, std::slice::from_ref(&b));

        std::fs::remove_dir_all(&b).unwrap();
        assert!(embedded_with(&c, dirs).is_empty());
        assert_eq!(embedded_among(&c, &resolved)[0].0, b);
    }

    /// #486: candidate validation on its own. Without a verified set, a row whose vector signature is stale stays live and is
    /// flagged stale; with one, an id the set lacks is dropped whatever its signature. An id with no live row is always dropped.
    #[test]
    fn validate_candidates_flags_stale_signatures_and_drops_ids_missing_from_verified() {
        let t = tempfile::tempdir().unwrap();
        let c = crate::store::open(&t.path().join("v.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r','a.md','sha',1,'indexed','t')",
            [],
        )
        .unwrap();
        let src = c.last_insert_rowid();
        let chunk = |text: &str| {
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,?2)",
                params![src, text],
            )
            .unwrap();
            c.last_insert_rowid()
        };
        let record = |fingerprint: &str| {
            c.execute(
                "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES(?1,'{}','p','validated',2)",
                [fingerprint],
            )
            .unwrap();
            c.last_insert_rowid()
        };
        let (fresh, edited) = (chunk("fresh"), chunk("edited"));
        let (current, revised) = (record("a"), record("b"));
        let sigs: std::collections::HashMap<(u8, i64), String> = [
            ((0, fresh), chunk_vector_signature("h", "fresh")),
            ((0, edited), chunk_vector_signature("h", "before the edit")),
            ((1, current), record_signature("p", 2)),
            ((1, revised), record_signature("p", 1)),
        ]
        .into_iter()
        .collect();
        let sig = |k: &(u8, i64)| sigs.get(k).map(String::as_str);
        let mut wanted = vec![
            (0, fresh),
            (0, edited),
            (0, i64::MAX),
            (1, current),
            (1, revised),
            (1, i64::MAX),
        ];
        wanted.sort_unstable();

        let v = validate_candidates(&c, &wanted, None, sig).unwrap();
        let mut hits: Vec<i64> = v.chunks.iter().copied().collect();
        hits.sort_unstable();
        assert_eq!(
            hits,
            vec![fresh, edited],
            "stale rows stay live, missing ids do not"
        );
        assert_eq!(v.records, FxHashSet::from_iter([current, revised]));
        assert_eq!(v.stale, FxHashSet::from_iter([(0, edited), (1, revised)]));

        let verified = Verified {
            current: vec![],
            chunks: HashSet::from([edited]),
            records: HashSet::from([current]),
        };
        let v = validate_candidates(&c, &wanted, Some(&verified), sig).unwrap();
        assert_eq!(v.chunks.iter().copied().collect::<Vec<_>>(), vec![edited]);
        assert_eq!(v.records, FxHashSet::from_iter([current]));
        assert!(
            v.stale.is_empty(),
            "the verified set vouches for signatures"
        );
    }

    #[test]
    fn similar_chunks_averages_models_respects_threshold_and_skips_private_or_stale() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("sim.db");
        let c = crate::store::open(&db, true).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let unit = |cos: f64| -> Vec<f64> {
            let mut v = vec![0.0; DIM];
            v[0] = cos;
            v[1] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        let add = |sid: i64, status: &str, scope: &str, text: &str| -> i64 {
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'memory:a',?2,'h',1,?3,'memory-v1')",
                params![sid, format!("memory:{sid}"), status],
            )
            .unwrap();
            c.execute(
                "INSERT INTO memories VALUES(?1,'fact',?2,'2026-11-25',NULL,NULL)",
                params![sid, scope],
            )
            .unwrap();
            crate::store::add_chunk(&c, sid, "H", None, 1, text, "").unwrap();
            c.query_row("SELECT id FROM chunks WHERE source_id=?1", [sid], |r| {
                r.get(0)
            })
            .unwrap()
        };
        let target = add(1, "indexed", "alpha", "Target fact");
        let high = add(2, "indexed", "alpha", "High similarity fact");
        let mid = add(3, "indexed", "alpha", "Mean above threshold");
        let low = add(4, "indexed", "alpha", "Mean below threshold");
        let personal = add(5, "indexed", "personal", "Private personal fact");
        let retired = add(6, "superseded", "alpha", "Superseded fact");
        let stale = add(7, "indexed", "alpha", "Mismatched signature fact");

        let seed = |cid: i64, text: &str, c1: f64, c2: f64, bad_m2_sig: bool| {
            let sig = chunk_vector_signature("H", text);
            let sig2 = if bad_m2_sig {
                "wrong-sig".to_string()
            } else {
                sig.clone()
            };
            c.execute(
                "INSERT INTO embeddings VALUES('m1','chunk',?1,?2,?3)",
                params![cid, sig, quantize_vector(&unit(c1))],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embeddings VALUES('m2','chunk',?1,?2,?3)",
                params![cid, sig2, quantize_vector(&unit(c2))],
            )
            .unwrap();
        };
        seed(target, "Target fact", 1.0, 1.0, false);
        seed(high, "High similarity fact", 0.95, 0.93, false); // mean 0.94
        seed(mid, "Mean above threshold", 0.90, 0.80, false); // mean 0.85
        seed(low, "Mean below threshold", 0.85, 0.70, false); // mean 0.775
        seed(personal, "Private personal fact", 1.0, 1.0, false);
        seed(retired, "Superseded fact", 1.0, 1.0, false);
        seed(stale, "Mismatched signature fact", 1.0, 1.0, true);

        let cands: HashSet<i64> = [target, high, mid, low, personal, retired, stale]
            .into_iter()
            .collect();
        let got = similar_chunks(
            &c,
            &["m1".to_string(), "m2".to_string()],
            &[target],
            &cands,
            0.80,
            5,
        )
        .unwrap();
        let hits = &got[&target];
        let ids: Vec<i64> = hits.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![high, mid]);
        assert!((hits[0].1 - 0.94).abs() < 0.01);
        assert!((hits[1].1 - 0.85).abs() < 0.01);

        // Missing model identity gracefully returns empty.
        let missing = similar_chunks(
            &c,
            &["no-such-model".to_string()],
            &[target],
            &cands,
            0.80,
            5,
        )
        .unwrap();
        assert!(missing.is_empty());
    }

    #[test]
    fn lowered_scan_limit_applies_to_shortlists_and_each_similarity_model() {
        // Run in a child so the override cannot affect concurrent tests.
        if std::env::var("FOOTNOTE_SCAN_LIMIT").as_deref() != Ok("1") {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("FOOTNOTE_SCAN_LIMIT", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let c = crate::semantic::resident_tests::cache_db(t.path());
        c.execute_batch(
            "INSERT INTO embeddings VALUES
            ('small','chunk',1,'sig',X'0000803f01'),
            ('large','chunk',1,'sig',X'0000803f01'),
            ('large','chunk',2,'sig',X'0000803f01');",
        )
        .unwrap();
        let recipes = ["small", "large"].map(|id| (PathBuf::new(), id.to_owned(), String::new()));
        assert!(scans_every_vector(&c, ["small"].into_iter()).unwrap());
        assert!(!scans_every_vector(&c, ["small", "large"].into_iter()).unwrap());
        let dense =
            Dense::shortlist(&c, &recipes, &[vec![1.0], vec![1.0]], &FxHashMap::default()).unwrap();
        assert!(
            dense.get(&(0, 1)).is_some(),
            "RaBitQ must supply the non-lexical candidate"
        );

        let ids = HashSet::from([1]);
        assert!(
            similar_chunks(&c, &["small".into(), "large".into()], &[1], &ids, 0.0, 1)
                .unwrap()
                .is_empty()
        );

        // A full count evaluates the third row's overflowing expression. OFFSET 1 stops before it.
        c.execute_batch(
            "ALTER TABLE embeddings RENAME TO vectors;
            CREATE VIEW embeddings AS SELECT * FROM vectors UNION ALL
            SELECT 'large','chunk',3,'sig',X'00' WHERE abs(-9223372036854775808);",
        )
        .unwrap();
        assert!(
            c.query_row(
                "SELECT count(*) FROM embeddings WHERE model='large'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .is_err()
        );
        assert!(
            similar_chunks(&c, &["large".into()], &[1], &ids, 0.0, 1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn scan_limit_offset_query_matches_count_boundary() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE embeddings (model TEXT NOT NULL, kind TEXT NOT NULL, id INTEGER NOT NULL, signature TEXT NOT NULL, vector BLOB NOT NULL, PRIMARY KEY (model, kind, id))",
        )
        .unwrap();
        let limit = 3i64;
        for id in 1..=limit {
            c.execute(
                "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',X'0000803f01')",
                [id],
            )
            .unwrap();
        }
        let exceeds = |lim: i64| exceeds_scan_limit(&c, "m", lim as usize).unwrap();
        assert!(!exceeds(limit), "exactly limit rows must not exceed");
        assert!(exceeds(limit - 1), "limit rows must exceed limit - 1");
        c.execute(
            "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',X'0000803f01')",
            [limit + 1],
        )
        .unwrap();
        assert!(exceeds(limit), "limit + 1 rows must exceed limit");
    }

    /// #485: with a warm resident matrix the scan decision reads its row count instead of walking `OFFSET` index entries, and it
    /// agrees with the SQL check for an empty model, one below, at and one above the limit; any write makes the cache cold again.
    #[test]
    fn scan_decision_uses_the_warm_matrix_count_and_matches_the_sql_check() {
        use crate::semantic::cache::warm_vector_count;
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = crate::semantic::resident_tests::cache_db(t.path());
        let insert = |id: i64| {
            c.execute(
                "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',X'0000803f01')",
                [id],
            )
            .unwrap();
        };
        let limit = 3usize;
        assert_eq!(warm_vector_count(&c, "m").unwrap(), None, "cold: unknown");
        for rows in 0..=limit + 1 {
            if rows > 0 {
                insert(rows as i64);
            }
            assert_eq!(
                warm_vector_count(&c, "m").unwrap(),
                None,
                "{rows}: a write cools it"
            );
            let cold = scans_within(&c, "m", limit).unwrap();
            assert_eq!(cold, !exceeds_scan_limit(&c, "m", limit).unwrap());
            assert_eq!(matrix(&c, "m").unwrap().keys.len(), rows);
            assert_eq!(warm_vector_count(&c, "m").unwrap(), Some(rows));
            let warm = scans_within(&c, "m", limit).unwrap();
            assert_eq!(warm, rows <= limit, "{rows} rows, limit {limit}");
            assert_eq!(warm, cold, "{rows}: warm and cold decisions agree");
        }
        assert_eq!(warm_vector_count(&c, "other").unwrap(), None, "per model");
    }

    #[test]
    fn check_recipes_reports_missing_stale_and_current_rows() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::semantic::MIGRATION).unwrap();
        let recipes = vec![(PathBuf::from("m"), "m".to_string(), "{}".to_string())];
        let missing = check_recipes(&c, &recipes).unwrap_err();
        assert_eq!(
            format!("{missing:#}"),
            "model not indexed; run rebuild-embeddings explicitly: Query returned no rows"
        );
        c.execute(
            "INSERT INTO embedding_models VALUES('m','{}','stale',384)",
            [],
        )
        .unwrap();
        let stale = check_recipes(&c, &recipes).unwrap_err();
        assert_eq!(
            format!("{stale:#}"),
            "embedding recipe changed; run rebuild-embeddings"
        );
        let current = helper_hash().unwrap();
        c.execute(
            "UPDATE embedding_models SET helper_sha256=?1 WHERE identity='m'",
            [&current],
        )
        .unwrap();
        check_recipes(&c, &recipes).unwrap();
    }

    #[test]
    fn strategy_mode_defaults_to_adaptive_with_legacy_rollback() {
        assert_eq!(StrategyMode::default(), StrategyMode::Adaptive);
        assert_eq!(StrategyMode::from_str_opt(None), StrategyMode::Adaptive);
        assert_eq!(StrategyMode::from_str_opt(Some("")), StrategyMode::Adaptive);
        assert_eq!(
            StrategyMode::from_str_opt(Some("adaptive")),
            StrategyMode::Adaptive
        );
        assert_eq!(
            StrategyMode::from_str_opt(Some("legacy")),
            StrategyMode::LegacyThreshold
        );
        assert_eq!(
            StrategyMode::from_str_opt(Some("legacy_threshold")),
            StrategyMode::LegacyThreshold
        );
        assert_eq!(
            StrategyMode::from_str_opt(Some("LEGACY")),
            StrategyMode::LegacyThreshold
        );
    }

    #[test]
    fn cpu_simd_caps_detection_is_deterministic_and_valid() {
        let a = CpuSimdCaps::detect();
        let b = CpuSimdCaps::detect();
        let c = CpuSimdCaps::detect_uncached();
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert!(matches!(
            a,
            CpuSimdCaps::Avx512 | CpuSimdCaps::Avx2 | CpuSimdCaps::Neon | CpuSimdCaps::Scalar
        ));
        assert!(!a.as_str().is_empty());
    }

    #[test]
    fn select_dense_strategy_covers_boundaries_selectivities_and_modes() {
        let make = |total_vectors, eligible_count, model_count, scan_limit, simd, has_rabitq| {
            StrategyInputs {
                total_vectors,
                eligible_count,
                model_count,
                scan_limit,
                simd,
                has_rabitq,
            }
        };

        // LegacyThreshold ignores eligible_count and SIMD tier.
        for eligible in [Some(0), Some(1), Some(100), Some(9_000), None] {
            for simd in [
                CpuSimdCaps::Avx512,
                CpuSimdCaps::Avx2,
                CpuSimdCaps::Neon,
                CpuSimdCaps::Scalar,
            ] {
                let within = select_dense_strategy(
                    StrategyMode::LegacyThreshold,
                    &make(10_000, eligible, 1, 50_000, simd, true),
                );
                assert_eq!(within.strategy, DenseStrategy::ExactInt8Scan);
                assert_eq!(within.simd, simd);

                let over_rb = select_dense_strategy(
                    StrategyMode::LegacyThreshold,
                    &make(50_001, eligible, 1, 50_000, simd, true),
                );
                assert_eq!(over_rb.strategy, DenseStrategy::RabitqRerank);

                let over_no_rb = select_dense_strategy(
                    StrategyMode::LegacyThreshold,
                    &make(50_001, eligible, 1, 50_000, simd, false),
                );
                assert_eq!(over_no_rb.strategy, DenseStrategy::LexicalShortlist);
            }
        }

        // Empty set & empty corpus skip immediately.
        let empty = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(10_000, Some(0), 1, 50_000, CpuSimdCaps::Avx2, true),
        );
        assert_eq!(empty.strategy, DenseStrategy::EmptySkip);
        assert_eq!(empty.selectivity, Some(0.0));

        let empty_corpus = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(0, None, 1, 50_000, CpuSimdCaps::Avx2, false),
        );
        assert_eq!(empty_corpus.strategy, DenseStrategy::EmptySkip);
        assert_eq!(empty_corpus.selectivity, None);

        // Tiny and selective sets (1%, 5%, 10%) choose EligibleDirectScan.
        for &elig in &[1usize, 100, 500, 1_000] {
            let d = select_dense_strategy(
                StrategyMode::Adaptive,
                &make(10_000, Some(elig), 1, 50_000, CpuSimdCaps::Avx2, false),
            );
            assert_eq!(
                d.strategy,
                DenseStrategy::EligibleDirectScan,
                "elig={elig} should use direct scan"
            );
        }

        // Broad (90%) and unfiltered (None) within scan_limit choose ExactInt8Scan.
        let broad = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(10_000, Some(9_000), 1, 50_000, CpuSimdCaps::Avx2, true),
        );
        assert_eq!(broad.strategy, DenseStrategy::ExactInt8Scan);

        let unfiltered = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(10_000, None, 1, 50_000, CpuSimdCaps::Avx2, true),
        );
        assert_eq!(unfiltered.strategy, DenseStrategy::ExactInt8Scan);
        assert_eq!(unfiltered.selectivity, None);

        // SIMD tier and model_count boundaries at 20% selectivity.
        let single_avx2_20 = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(10_000, Some(2_000), 1, 50_000, CpuSimdCaps::Avx2, false),
        );
        assert_eq!(single_avx2_20.strategy, DenseStrategy::ExactInt8Scan);

        let dual_avx2_20 = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(10_000, Some(2_000), 2, 50_000, CpuSimdCaps::Avx2, false),
        );
        assert_eq!(dual_avx2_20.strategy, DenseStrategy::EligibleDirectScan);

        let single_scalar_20 = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(10_000, Some(2_000), 1, 50_000, CpuSimdCaps::Scalar, false),
        );
        assert_eq!(single_scalar_20.strategy, DenseStrategy::EligibleDirectScan);

        // Over scan_limit boundary: small eligible set stays exact via EligibleDirectScan.
        let over_small = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(50_001, Some(500), 1, 50_000, CpuSimdCaps::Avx2, true),
        );
        assert_eq!(over_small.strategy, DenseStrategy::EligibleDirectScan);

        // Over scan_limit boundary: broad/unfiltered chooses RaBitQ if present, else LexicalShortlist.
        let over_rb = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(50_001, Some(25_000), 1, 50_000, CpuSimdCaps::Avx2, true),
        );
        assert_eq!(over_rb.strategy, DenseStrategy::RabitqRerank);

        let over_no_rb = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(50_001, None, 1, 50_000, CpuSimdCaps::Avx2, false),
        );
        assert_eq!(over_no_rb.strategy, DenseStrategy::LexicalShortlist);

        // Exact scan_limit boundary (50_000 <= 50_000).
        let at_limit = select_dense_strategy(
            StrategyMode::Adaptive,
            &make(50_000, None, 1, 50_000, CpuSimdCaps::Avx2, true),
        );
        assert_eq!(at_limit.strategy, DenseStrategy::ExactInt8Scan);
    }

    #[test]
    fn adaptive_search_empty_skip_private_exclusion_and_exact_parity() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 40);
        // Mark chunk 2 as private personal memory: must never appear under any strategy.
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(2,'fact','personal','2026-01-01')",
            [],
        )
        .unwrap();
        let recipes = [resolve(&model).unwrap()];

        // 1. Empty explicit eligible set -> EmptySkip, 0 rows, diagnostic strategy_decision.
        let empty_filter = crate::records::Filters {
            only: Some(HashSet::new()),
            ..Default::default()
        };
        let empty_res = search_resolved_with_mode(
            &c,
            "alpha",
            10,
            20,
            &empty_filter,
            &recipes,
            StrategyMode::Adaptive,
        )
        .unwrap();
        assert_eq!(empty_res["strategy"], "empty_skip");
        assert_eq!(empty_res["strategy_decision"]["strategy"], "empty_skip");
        assert_eq!(empty_res["results"].as_array().unwrap().len(), 0);
        assert_eq!(empty_res["candidates"], 0);
        assert_eq!(empty_res["with_vectors"], 0);

        // 2. Filter targeting only a private chunk -> EmptySkip, 0 rows.
        let priv_only_filter = crate::records::Filters {
            only: Some(HashSet::from([2])),
            ..Default::default()
        };
        let priv_res = search_resolved_with_mode(
            &c,
            "alpha",
            10,
            20,
            &priv_only_filter,
            &recipes,
            StrategyMode::Adaptive,
        )
        .unwrap();
        assert_eq!(priv_res["strategy"], "empty_skip");
        assert_eq!(priv_res["results"].as_array().unwrap().len(), 0);

        // 3. Structured filter matching 0 records -> EmptySkip, 0 rows.
        let no_rec_filter = crate::records::Filters {
            status: Some("validated".to_string()),
            ..Default::default()
        };
        let no_rec_res = search_resolved_with_mode(
            &c,
            "alpha",
            10,
            20,
            &no_rec_filter,
            &recipes,
            StrategyMode::Adaptive,
        )
        .unwrap();
        assert_eq!(no_rec_res["strategy"], "empty_skip");
        assert_eq!(no_rec_res["results"].as_array().unwrap().len(), 0);

        // 4. Held-out selectivities (1/40=2.5%, 2/40=5%, 4/40=10%, 36/40=90%, None): exact parity with LegacyThreshold
        // and private chunk 2 excluded everywhere.
        let subsets: Vec<(&str, Option<HashSet<i64>>, &str)> = vec![
            ("tiny", Some(HashSet::from([1, 2])), "eligible_direct_scan"),
            (
                "5pct",
                Some(HashSet::from([2, 5, 10])),
                "eligible_direct_scan",
            ),
            (
                "10pct",
                Some(HashSet::from([1, 2, 7, 13, 21])),
                "eligible_direct_scan",
            ),
            ("90pct", Some((1..=36).collect()), "exact_int8_scan"),
            ("unfiltered", None, "exact_int8_scan"),
        ];
        for (label, only, expected_strategy) in subsets {
            let f = crate::records::Filters {
                only,
                ..Default::default()
            };
            let legacy = search_resolved_with_mode(
                &c,
                "alpha",
                20,
                20,
                &f,
                &recipes,
                StrategyMode::LegacyThreshold,
            )
            .unwrap();
            let adaptive = search_resolved_with_mode(
                &c,
                "alpha",
                20,
                20,
                &f,
                &recipes,
                StrategyMode::Adaptive,
            )
            .unwrap();

            assert_eq!(legacy["strategy"], "full_dense_scan", "{label}");
            assert!(
                legacy.get("strategy_decision").is_none(),
                "{label}: legacy must not add strategy_decision"
            );
            assert_eq!(adaptive["strategy"], expected_strategy, "{label}");
            assert_eq!(
                adaptive["strategy_decision"]["strategy"], expected_strategy,
                "{label}"
            );
            assert_eq!(
                adaptive["results"], legacy["results"],
                "{label}: results parity mismatch"
            );
            assert_eq!(
                adaptive["records"], legacy["records"],
                "{label}: records parity mismatch"
            );
            assert!(
                !ids(&adaptive).contains(&2),
                "{label}: private chunk 2 leaked"
            );
        }
    }

    #[test]
    fn adaptive_zero_vectors_matches_legacy_lexical_results() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 2);
        c.execute("DELETE FROM embeddings", []).unwrap();
        c.execute(
            "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('f',json_object('root_cause','alpha failure'),'s','validated',1)",
            [],
        )
        .unwrap();
        let recipes = [resolve(&model).unwrap()];
        let filters = crate::records::Filters::default();
        let legacy = search_resolved_with_mode(
            &c,
            "alpha",
            10,
            20,
            &filters,
            &recipes,
            StrategyMode::LegacyThreshold,
        )
        .unwrap();
        let adaptive = search_resolved_with_mode(
            &c,
            "alpha",
            10,
            20,
            &filters,
            &recipes,
            StrategyMode::Adaptive,
        )
        .unwrap();
        assert!(!legacy["results"].as_array().unwrap().is_empty());
        assert!(!legacy["records"].as_array().unwrap().is_empty());
        assert_eq!(adaptive["strategy_decision"]["reason"], "vectors_empty");
        assert_eq!(adaptive["dense_strategy"], "empty_skip");
        assert_eq!(adaptive["with_vectors"], 0);
        assert_eq!(adaptive["lexical_fallback"], true);
        assert_eq!(legacy["dense_strategy"], "full_dense_scan");
        assert_eq!(legacy["with_vectors"], 0);
        assert_eq!(legacy["lexical_fallback"], true);
        assert_eq!(adaptive["results"], legacy["results"]);
        assert_eq!(adaptive["records"], legacy["records"]);
    }

    #[test]
    fn strict_hybrid_rejects_missing_deleted_orphan_and_mixed_ensemble_vectors() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model_a) = corpus(t.path(), 3);
        let filters = crate::records::Filters::default();

        // 1. Populated DB succeeds under strict hybrid and exposes non-fallback metadata.
        let ok = filters
            .hybrid_search_strict(&c, "alpha", 5, std::slice::from_ref(&model_a))
            .unwrap();
        assert_eq!(ok["mode"], "hybrid_cc");
        assert_eq!(ok["strategy"], "exact_int8_scan");
        assert_eq!(ok["dense_strategy"], "exact_int8_scan");
        assert_eq!(ok["lexical_fallback"], false);
        assert!(ok["with_vectors"].as_u64().unwrap() > 0);

        // 2. Mixed 2-model ensemble: model_a has live vectors, model_b was never embedded.
        let model_b = t.path().join("model_b");
        std::fs::create_dir(&model_b).unwrap();
        std::fs::write(
            model_b.join("manifest.json"),
            br#"{"runtime":"onnx","dimension":384,"pooling":"mean"}"#,
        )
        .unwrap();
        let (id_b, manifest_b) = identity(&model_b).unwrap();
        let err = filters
            .hybrid_search_strict(&c, "alpha", 5, &[model_a.clone(), model_b.clone()])
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&model_b.display().to_string()) && msg.contains("found 0"),
            "mixed ensemble error should name the empty model: {msg}"
        );

        // 3. Mixed 2-model ensemble: model_b has an embedding_models row, still 0 embeddings rows.
        c.execute(
            "INSERT INTO embedding_models VALUES(?1,?2,?3,?4)",
            params![id_b, manifest_b, helper_hash().unwrap(), DIM as i64],
        )
        .unwrap();
        let err = filters
            .hybrid_search_strict(&c, "alpha", 5, &[model_a.clone(), model_b.clone()])
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&model_b.display().to_string()) && msg.contains("found 0"),
            "registered model with zero vectors must fail strict hybrid: {msg}"
        );

        // 4. Vectors belonging only to superseded sources are not live vectors.
        c.execute("UPDATE sources SET status='superseded'", [])
            .unwrap();
        let err = filters
            .hybrid_search_strict(&c, "alpha", 5, std::slice::from_ref(&model_a))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains(&model_a.display().to_string()),
            "orphan-only vectors must fail strict hybrid: {err:#}"
        );

        // 5. Restoring indexed status then deleting all embeddings rows fails strict hybrid,
        // while non-strict hybrid still falls back to lexical with explicit metadata.
        c.execute("UPDATE sources SET status='indexed'", [])
            .unwrap();
        c.execute("DELETE FROM embeddings", []).unwrap();
        let err = filters
            .hybrid_search_strict(&c, "alpha", 5, std::slice::from_ref(&model_a))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains(&model_a.display().to_string()),
            "deleted vectors must fail strict hybrid: {err:#}"
        );
        let fallback = search(&c, "alpha", 5, &filters, std::slice::from_ref(&model_a)).unwrap();
        assert_eq!(fallback["mode"], "hybrid_cc");
        assert_eq!(fallback["dense_strategy"], "empty_skip");
        assert_eq!(fallback["with_vectors"], 0);
        assert_eq!(fallback["lexical_fallback"], true);
        assert!(!fallback["results"].as_array().unwrap().is_empty());

        // 6. Never-embedded DB (no embedding_models row) fails strict hybrid naming the model.
        let fresh_db = crate::store::open(&t.path().join("fresh.db"), true).unwrap();
        let err = filters
            .hybrid_search_strict(&fresh_db, "alpha", 5, std::slice::from_ref(&model_a))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains(&model_a.display().to_string()),
            "never-embedded DB must fail strict hybrid naming the model: {err:#}"
        );
    }

    #[test]
    fn hybrid_json_and_recall_expose_dense_usage_across_populated_empty_and_skipped() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 4);
        let recipes = [resolve(&model).unwrap()];
        let filters = crate::records::Filters::default();

        // Populated DB: both Adaptive and LegacyThreshold report dense vectors and no fallback.
        for (mode, expected_strategy) in [
            (StrategyMode::Adaptive, "exact_int8_scan"),
            (StrategyMode::LegacyThreshold, "full_dense_scan"),
        ] {
            let json =
                search_resolved_with_mode(&c, "alpha", 10, 20, &filters, &recipes, mode).unwrap();
            assert_eq!(json["dense_strategy"], expected_strategy, "{mode:?}");
            assert_eq!(json["lexical_fallback"], false, "{mode:?}");
            assert!(json["with_vectors"].as_u64().unwrap() > 0, "{mode:?}");

            let recall = recall_resolved(&c, "alpha", 10, &filters, &recipes, mode).unwrap();
            assert_eq!(recall.mode, "hybrid_cc", "{mode:?}");
            assert_eq!(recall.dense_strategy, Some(expected_strategy), "{mode:?}");
            assert!(!recall.lexical_fallback, "{mode:?}");
            assert!(recall.with_vectors > 0, "{mode:?}");
        }

        // Empty eligible set skips before scoring: not a lexical fallback.
        let empty_eligible = crate::records::Filters {
            only: Some(HashSet::new()),
            ..Default::default()
        };
        let skipped = search_resolved_with_mode(
            &c,
            "alpha",
            10,
            20,
            &empty_eligible,
            &recipes,
            StrategyMode::Adaptive,
        )
        .unwrap();
        assert_eq!(skipped["dense_strategy"], "empty_skip");
        assert_eq!(skipped["with_vectors"], 0);
        assert_eq!(skipped["lexical_fallback"], false);
        let skipped_recall = recall_resolved(
            &c,
            "alpha",
            10,
            &empty_eligible,
            &recipes,
            StrategyMode::Adaptive,
        )
        .unwrap();
        assert_eq!(skipped_recall.dense_strategy, Some("empty_skip"));
        assert_eq!(skipped_recall.with_vectors, 0);
        assert!(!skipped_recall.lexical_fallback);

        // Zero stored vectors: both Adaptive and LegacyThreshold report lexical_fallback == true.
        c.execute("DELETE FROM embeddings", []).unwrap();
        for (mode, expected_strategy) in [
            (StrategyMode::Adaptive, "empty_skip"),
            (StrategyMode::LegacyThreshold, "full_dense_scan"),
        ] {
            let json =
                search_resolved_with_mode(&c, "alpha", 10, 20, &filters, &recipes, mode).unwrap();
            assert_eq!(json["dense_strategy"], expected_strategy, "{mode:?}");
            assert_eq!(json["with_vectors"], 0, "{mode:?}");
            assert_eq!(json["lexical_fallback"], true, "{mode:?}");

            let recall = recall_resolved(&c, "alpha", 10, &filters, &recipes, mode).unwrap();
            assert_eq!(recall.mode, "hybrid_cc", "{mode:?}");
            assert_eq!(recall.dense_strategy, Some(expected_strategy), "{mode:?}");
            assert_eq!(recall.with_vectors, 0, "{mode:?}");
            assert!(recall.lexical_fallback, "{mode:?}");
        }
    }

    /// #814: on a cold cache over `FOOTNOTE_SCAN_LIMIT`, default `Adaptive` mode warms RaBitQ,
    /// reports `rabitq_rerank` in `strategy` and `strategy_decision`, and recalls a semantic-only
    /// match with zero keyword overlap (matching `LegacyThreshold`).
    #[test]
    fn adaptive_over_scan_limit_cold_cache_warms_rabitq_and_recalls_semantic_only_match() {
        // Run in a child process so `FOOTNOTE_SCAN_LIMIT` cannot affect concurrent tests.
        if std::env::var("FOOTNOTE_SCAN_LIMIT").as_deref() != Ok("2") {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("FOOTNOTE_SCAN_LIMIT", "2")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 5);
        let recipes = [resolve(&model).unwrap()];
        let id = recipes[0].1.clone();

        // Add chunk 6 with zero keyword overlap with "quantum", aligned with query dim 1.
        let (heading, text) = ("ZetaHeading", "unrelated vocabulary zeta");
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(6,'','p6.md','h6',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(id,source_id,heading,line,text) VALUES(6,6,?1,'1',?2)",
            params![heading, text],
        )
        .unwrap();
        let mut target_vec = vec![0.0; DIM];
        target_vec[1] = 1.0;
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',6,?2,?3)",
            params![
                &id,
                chunk_vector_signature(heading, text),
                quantize(&target_vec)
            ],
        )
        .unwrap();

        // Cold cache: clear all resident matrices, RaBitQ indices, verified sets, and query vectors.
        crate::semantic::unload();
        assert_eq!(
            crate::semantic::cache::warm_rabitq_count(&c, &id).unwrap(),
            None
        );
        crate::semantic::pool::QUERY_VECTORS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .push(((id.clone(), "quantum".to_string()), Arc::from(target_vec)));

        let filters = crate::records::Filters::default();
        let cold = search_resolved(&c, "quantum", 10, &filters, &recipes).unwrap();
        let expected_reason = if CpuSimdCaps::detect() == CpuSimdCaps::Scalar {
            "over_scan_limit_rabitq_rerank_scalar"
        } else {
            "over_scan_limit_rabitq_rerank"
        };
        assert_eq!(cold["strategy"], "rabitq_rerank", "{cold}");
        assert_eq!(cold["strategy_decision"]["strategy"], "rabitq_rerank");
        assert_eq!(cold["strategy_decision"]["reason"], expected_reason);
        assert_eq!(
            ids(&cold).first().copied(),
            Some(6),
            "zero-keyword-overlap semantic match must be recalled: {cold}"
        );
        assert_eq!(
            crate::semantic::cache::warm_rabitq_count(&c, &id).unwrap(),
            Some(6),
            "RaBitQ cache must be warm after Adaptive cold search"
        );

        // Subsequent warm query uses the cached RaBitQ index and produces identical results.
        let warm = search_resolved(&c, "quantum", 10, &filters, &recipes).unwrap();
        assert_eq!(warm["strategy"], "rabitq_rerank");
        assert_eq!(warm["strategy_decision"], cold["strategy_decision"]);
        assert_eq!(warm["results"], cold["results"]);

        // Recall matches LegacyThreshold on the same zero-keyword-overlap query.
        let legacy = search_resolved_with_mode(
            &c,
            "quantum",
            10,
            20,
            &filters,
            &recipes,
            StrategyMode::LegacyThreshold,
        )
        .unwrap();
        assert_eq!(legacy["results"], cold["results"]);
    }

    /// #814: `Adaptive` never warms RaBitQ for `EmptySkip`, `EligibleDirectScan`, or `ExactInt8Scan`,
    /// preserves private chunk exclusion under warmed `RabitqRerank`, and stays cleanly on
    /// `LexicalShortlist` when RaBitQ cannot be built (corrupt vector) or has no live vectors.
    #[test]
    fn adaptive_rabitq_warm_respects_strategy_guards_privacy_and_fallback() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 5);
        let recipes = [resolve(&model).unwrap()];
        let id = recipes[0].1.clone();

        let seed_query = |q: &str, axis: usize| {
            let mut v = vec![0.0; DIM];
            v[axis] = 1.0;
            crate::semantic::pool::QUERY_VECTORS
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .push(((id.clone(), q.to_string()), Arc::from(v)));
        };

        // 1. EmptySkip, EligibleDirectScan (over limit), and ExactInt8Scan (within limit) do NOT warm RaBitQ.
        crate::semantic::unload();
        seed_query("alpha", 0);
        let empty = search_resolved_with_mode_and_limit(
            &c,
            "alpha",
            10,
            20,
            &crate::records::Filters {
                only: Some(HashSet::new()),
                ..Default::default()
            },
            &recipes,
            StrategyMode::Adaptive,
            2,
        )
        .unwrap();
        assert_eq!(empty["strategy"], "empty_skip");
        assert_eq!(
            crate::semantic::cache::warm_rabitq_count(&c, &id).unwrap(),
            None
        );

        let direct = search_resolved_with_mode_and_limit(
            &c,
            "alpha",
            10,
            20,
            &crate::records::Filters {
                only: Some(HashSet::from([1])),
                ..Default::default()
            },
            &recipes,
            StrategyMode::Adaptive,
            2,
        )
        .unwrap();
        assert_eq!(direct["strategy"], "eligible_direct_scan");
        assert_eq!(
            crate::semantic::cache::warm_rabitq_count(&c, &id).unwrap(),
            None
        );

        let exact = search_resolved_with_mode_and_limit(
            &c,
            "alpha",
            10,
            20,
            &crate::records::Filters::default(),
            &recipes,
            StrategyMode::Adaptive,
            100,
        )
        .unwrap();
        assert_eq!(exact["strategy"], "exact_int8_scan");
        assert_eq!(
            crate::semantic::cache::warm_rabitq_count(&c, &id).unwrap(),
            None
        );

        // 2. Private chunk aligned with query vector must never leak under warmed RabitqRerank.
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(6,'','p6.md','h6',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(6,'fact','personal','2026-01-01')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(id,source_id,heading,line,text) VALUES(6,6,'Priv','1','secret private zeta')",
            [],
        )
        .unwrap();
        let mut priv_vec = vec![0.0; DIM];
        priv_vec[2] = 1.0;
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',6,?2,?3)",
            params![
                &id,
                chunk_vector_signature("Priv", "secret private zeta"),
                quantize_vector(&priv_vec)
            ],
        )
        .unwrap();
        crate::semantic::unload();
        seed_query("quantum", 2);
        let priv_res = search_resolved_with_mode_and_limit(
            &c,
            "quantum",
            10,
            20,
            &crate::records::Filters::default(),
            &recipes,
            StrategyMode::Adaptive,
            2,
        )
        .unwrap();
        assert_eq!(priv_res["strategy"], "rabitq_rerank");
        assert!(
            !ids(&priv_res).contains(&6),
            "private chunk must never leak under warmed RaBitQ: {priv_res}"
        );

        // 3. Corrupt vector prevents RaBitQ build -> cleanly stays on LexicalShortlist.
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(7,'','p7.md','h7',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(id,source_id,heading,line,text) VALUES(7,7,'Bad','1','corrupt vector only')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',7,'sig',X'00')",
            [&id],
        )
        .unwrap();
        crate::semantic::unload();
        seed_query("alpha", 0);
        let fallback = search_resolved_with_mode_and_limit(
            &c,
            "alpha",
            10,
            20,
            &crate::records::Filters::default(),
            &recipes,
            StrategyMode::Adaptive,
            2,
        )
        .unwrap();
        assert_eq!(fallback["strategy"], "lexical_shortlist", "{fallback}");
        assert_eq!(
            fallback["strategy_decision"]["strategy"],
            "lexical_shortlist"
        );
        assert_eq!(
            crate::semantic::cache::warm_rabitq_count(&c, &id).unwrap(),
            None
        );
        assert!(
            !ids(&fallback).is_empty(),
            "lexical hits must still be returned on RaBitQ fallback"
        );

        // 4. Empty live RaBitQ (all sources non-indexed) -> cleanly stays on LexicalShortlist.
        c.execute("DELETE FROM embeddings WHERE id=7", []).unwrap();
        c.execute("UPDATE sources SET status='superseded'", [])
            .unwrap();
        crate::semantic::unload();
        seed_query("alpha", 0);
        let empty_live = search_resolved_with_mode_and_limit(
            &c,
            "alpha",
            10,
            20,
            &crate::records::Filters::default(),
            &recipes,
            StrategyMode::Adaptive,
            2,
        )
        .unwrap();
        assert_eq!(empty_live["strategy"], "lexical_shortlist", "{empty_live}");
        assert_eq!(
            empty_live["strategy_decision"]["strategy"],
            "lexical_shortlist"
        );
        assert_eq!(
            crate::semantic::cache::warm_rabitq_count(&c, &id).unwrap(),
            None
        );
    }

    /// Release benchmark for #734 comparing dense retrieval strategies across corpus sizes
    /// (`1k`, `10k`, `50k`) and selectivities (`0%`, `1%`, `10%`, `100%`).
    /// Run with:
    /// `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search semantic::search::tests::bench_ -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_dense_strategy() {
        use crate::semantic::cache::{Matrix, SigStore};
        use crate::semantic::rabitq::RabitqIndex;

        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_dense_strategy (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }

        const DIM: usize = 384;
        const TOP_K: usize = 20;
        const WARMUP: usize = 3;
        const ITERS: usize = 15;
        let simd = CpuSimdCaps::detect();
        let avail_cpus = std::thread::available_parallelism().map_or(1, |p| p.get());

        let stats = |samples: &[f64]| -> (f64, f64) {
            let mut s = samples.to_vec();
            s.sort_by(|a, b| a.total_cmp(b));
            let p50 = s[s.len() / 2];
            let p95_idx = ((s.len() as f64 * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(s.len() - 1);
            (p50, s[p95_idx])
        };

        let mut rows_json = Vec::new();
        for &n in &[1_000usize, 10_000usize, 50_000usize] {
            let mut state = 0x7340_feed_cafe_beefu64 ^ ((n as u64) << 16);
            let mut next_f64 = || -> f64 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((state >> 11) as f64 / ((1u64 << 53) as f64)) * 2.0 - 1.0
            };
            let mut unit_vec = || -> Vec<f32> {
                let v: Vec<f64> = (0..DIM).map(|_| next_f64()).collect();
                let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
                v.into_iter().map(|x| (x / norm) as f32).collect()
            };

            let q = unit_vec();
            let mut keys = Vec::with_capacity(n);
            let mut sigs = SigStore::with_capacity(n);
            let mut scale = Vec::with_capacity(n);
            let mut q_data = Vec::with_capacity(n * DIM);
            let mut rb_rows = Vec::with_capacity(n);
            let shared_sig = "sig";

            for i in 0..n {
                let mut v = unit_vec();
                // Plant a clear signal so top-k recall/parity comparisons are non-degenerate.
                let w = ((n - i) as f32 / n as f32) * 0.45;
                for (vi, &qi) in v.iter_mut().zip(&q) {
                    *vi = *vi * (1.0 - w) + qi * w;
                }
                let norm = v
                    .iter()
                    .map(|&x| f64::from(x).powi(2))
                    .sum::<f64>()
                    .sqrt()
                    .max(1e-12);
                v.iter_mut()
                    .for_each(|x| *x = (f64::from(*x) / norm) as f32);
                let blob = quantize(&v);
                scale.push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                q_data.extend(blob[4..].iter().map(|&b| b as i8));
                keys.push((0u8, i as i64 + 1));
                sigs.push(shared_sig);
                rb_rows.push(((0u8, i as i64 + 1), v));
            }

            let sig_bytes = sigs.text.len() + sigs.ends.len() * std::mem::size_of::<usize>();
            let matrix_bytes = n
                * (DIM * std::mem::size_of::<i8>()
                    + std::mem::size_of::<f32>()
                    + std::mem::size_of::<(u8, i64)>())
                + sig_bytes;
            let mat = Arc::new(Matrix {
                dim: DIM,
                keys,
                sigs,
                scale,
                q: q_data,
            });
            let rabitq = RabitqIndex::build_from_vectors(DIM, &rb_rows).unwrap();
            let rabitq_bytes = rabitq.code_bytes() + n * std::mem::size_of::<(u8, i64)>();
            drop(rb_rows);
            let mats = [Arc::clone(&mat)];
            let qvecs = [q.clone()];
            let weights = [1.0];

            for &sel_pct in &[0usize, 1, 10, 100] {
                let elig_count = match sel_pct {
                    0 => Some(0),
                    100 => None,
                    p => Some((n * p / 100).max(1)),
                };
                let elig_set: Option<HashSet<i64>> = elig_count.map(|cnt| {
                    let Some(step) = n.checked_div(cnt).map(|s| s.max(1)) else {
                        return HashSet::new();
                    };
                    // Evenly stride eligible IDs across the corpus.
                    (0..cnt).map(|idx| ((idx * step) % n) as i64 + 1).collect()
                });
                let mut elig_keys: Vec<(u8, i64)> = elig_set
                    .as_ref()
                    .map(|s| s.iter().map(|&id| (0, id)).collect())
                    .unwrap_or_default();
                elig_keys.sort_unstable();
                elig_keys.dedup();
                let keep = |kind: u8, id: i64| {
                    kind == 0 && elig_set.as_ref().is_none_or(|s| s.contains(&id))
                };

                let decision = select_dense_strategy(
                    StrategyMode::Adaptive,
                    &StrategyInputs {
                        total_vectors: n,
                        eligible_count: elig_count,
                        model_count: 1,
                        scan_limit: crate::semantic::SCAN_LIMIT,
                        simd,
                        has_rabitq: true,
                    },
                );

                // Baseline: ExactInt8Scan
                let t_cold = std::time::Instant::now();
                let base_cold = Dense::scan_weighted(&mats, &qvecs, None, keep, &weights);
                let exact_cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
                let base_top = base_cold.top(TOP_K);
                for _ in 0..WARMUP {
                    let d = Dense::scan_weighted(&mats, &qvecs, None, keep, &weights);
                    std::hint::black_box(d.top(TOP_K));
                }
                let mut exact_samples = Vec::with_capacity(ITERS);
                for _ in 0..ITERS {
                    let t = std::time::Instant::now();
                    let d = Dense::scan_weighted(&mats, &qvecs, None, keep, &weights);
                    std::hint::black_box(d.top(TOP_K));
                    exact_samples.push(t.elapsed().as_secs_f64() * 1000.0);
                }
                let (exact_p50, exact_p95) = stats(&exact_samples);

                // EmptySkip (0%)
                let empty_skip = if sel_pct == 0 {
                    let t0 = std::time::Instant::now();
                    let empty: Vec<(u8, i64)> = Vec::new();
                    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    assert_eq!(base_top, empty);
                    Some(json!({
                        "cold_ms": cold_ms,
                        "warm_p50_ms": 0.0,
                        "warm_p95_ms": 0.0,
                        "exact_top_k_parity": true,
                        "recall_at_k": 1.0,
                        "resident_bytes": 0
                    }))
                } else {
                    None
                };

                // EligibleDirectScan (explicit eligible sets)
                let direct_scan = if elig_set.is_some() {
                    let t0 = std::time::Instant::now();
                    let d_cold =
                        Dense::direct_scan_weighted(&mats, &qvecs, None, &elig_keys, &weights);
                    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let d_top = d_cold.top(TOP_K);
                    assert_eq!(
                        d_top, base_top,
                        "direct scan parity failed at n={n} sel={sel_pct}%"
                    );
                    for _ in 0..WARMUP {
                        let d =
                            Dense::direct_scan_weighted(&mats, &qvecs, None, &elig_keys, &weights);
                        std::hint::black_box(d.top(TOP_K));
                    }
                    let mut samples = Vec::with_capacity(ITERS);
                    for _ in 0..ITERS {
                        let t = std::time::Instant::now();
                        let d =
                            Dense::direct_scan_weighted(&mats, &qvecs, None, &elig_keys, &weights);
                        std::hint::black_box(d.top(TOP_K));
                        samples.push(t.elapsed().as_secs_f64() * 1000.0);
                    }
                    let (p50, p95) = stats(&samples);
                    let working_bytes = elig_keys.len()
                        * (std::mem::size_of::<(u8, i64)>() + std::mem::size_of::<f32>() * 2);
                    Some(json!({
                        "cold_ms": cold_ms,
                        "warm_p50_ms": p50,
                        "warm_p95_ms": p95,
                        "exact_top_k_parity": true,
                        "recall_at_k": 1.0,
                        "resident_bytes": matrix_bytes,
                        "working_bytes": working_bytes
                    }))
                } else {
                    None
                };

                // RabitqRerank (1-bit POPCNT prefilter + exact int8 rerank)
                let rerank_top_m = super::SHORTLIST;
                let run_rabitq = || {
                    let cand_keys = rabitq.top_m(&q, rerank_top_m, &keep).unwrap();
                    let mut sorted = cand_keys;
                    sorted.sort_unstable();
                    sorted.dedup();
                    Dense::direct_scan_weighted(&mats, &qvecs, None, &sorted, &weights)
                };
                let t0 = std::time::Instant::now();
                let rb_cold = run_rabitq();
                let rb_cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let rb_top = rb_cold.top(TOP_K);
                let base_set: HashSet<(u8, i64)> = base_top.iter().copied().collect();
                let hits = rb_top.iter().filter(|k| base_set.contains(k)).count();
                let recall = if base_top.is_empty() {
                    1.0
                } else {
                    hits as f64 / base_top.len() as f64
                };
                let rb_exact = rb_top == base_top;
                for _ in 0..WARMUP {
                    let d = run_rabitq();
                    std::hint::black_box(d.top(TOP_K));
                }
                let mut rb_samples = Vec::with_capacity(ITERS);
                for _ in 0..ITERS {
                    let t = std::time::Instant::now();
                    let d = run_rabitq();
                    std::hint::black_box(d.top(TOP_K));
                    rb_samples.push(t.elapsed().as_secs_f64() * 1000.0);
                }
                let (rb_p50, rb_p95) = stats(&rb_samples);

                println!(
                    "BENCH n={n} sel={sel_pct}% selected={} exact_p50={exact_p50:.3}ms exact_p95={exact_p95:.3}ms rb_p50={rb_p50:.3}ms rb_recall={recall:.3}",
                    decision.strategy.as_str()
                );

                rows_json.push(json!({
                    "corpus_vectors": n,
                    "selectivity_pct": sel_pct,
                    "eligible_count": elig_count,
                    "strategy_decision": decision,
                    "exact_int8_scan": {
                        "cold_ms": exact_cold_ms,
                        "warm_p50_ms": exact_p50,
                        "warm_p95_ms": exact_p95,
                        "exact_top_k_parity": true,
                        "recall_at_k": 1.0,
                        "resident_bytes": matrix_bytes
                    },
                    "empty_skip": empty_skip,
                    "eligible_direct_scan": direct_scan,
                    "rabitq_rerank": {
                        "cold_ms": rb_cold_ms,
                        "warm_p50_ms": rb_p50,
                        "warm_p95_ms": rb_p95,
                        "exact_top_k_parity": rb_exact,
                        "recall_at_k": recall,
                        "resident_bytes": rabitq_bytes + matrix_bytes,
                        "rabitq_index_bytes": rabitq_bytes
                    }
                }));
            }
        }

        let report = json!({
            "issue": 734,
            "benchmark": "bench_dense_strategy",
            "profile": "release",
            "dimension": DIM,
            "top_k": TOP_K,
            "warmup": WARMUP,
            "iterations": ITERS,
            "scan_limit": crate::semantic::SCAN_LIMIT,
            "cpu_simd_tier": simd.as_str(),
            "available_cpus": avail_cpus,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "hnsw_status": "declined: persistent index migration and build/storage non-goals (#734)",
            "scope_note": "Single-host synthetic measurement only. Do not infer these timings as cross-machine crossover points.",
            "cases": rows_json
        });

        let out_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/benchmarks/search-734-dense-strategy.json");
        std::fs::create_dir_all(out_path.parent().unwrap()).unwrap();
        std::fs::write(
            &out_path,
            serde_json::to_string_pretty(&report).unwrap() + "\n",
        )
        .unwrap();
        println!("WROTE {}", out_path.display());
    }

    #[test]
    fn build_answer_skips_deleted_records_and_fills_remaining_limit() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::store::open(&dir.path().join("mem.db"), true).unwrap();
        c.execute(
            "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(10,'fp10','{\"root_cause\":\"alive\"}','sha10','validated',1)",
            [],
        )
        .unwrap();
        let cands = vec![
            Cand {
                kind: 1,
                id: 999, // concurrently deleted before get_batch
                lex: None,
                dense: None,
                dense_cos: Some(0.9),
            },
            Cand {
                kind: 1,
                id: 10,
                lex: None,
                dense: None,
                dense_cos: Some(0.8),
            },
        ];
        let ranked = vec![(0, 2.0), (1, 1.0)];
        let (hits, records) =
            build_answer(&c, &ranked, &cands, &crate::records::Filters::default(), 2).unwrap();
        assert!(hits.is_empty());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["id"], json!(10));
    }
}
