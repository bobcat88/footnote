//! Hybrid search over the stored vectors, model resolution and chunk similarity.
use super::cache::{
    Verified, matrix, matrix_with_fp, verified, verified_with_fp, warm_vector_count,
};
use super::fuse::{Cand, Dense, fuse};
use super::lang::model_z_weights;
use super::pool::query_vectors;
use super::quant::dot_i8;
use super::{
    ALPHA, MAX_MODELS, POOL, SHORTLIST, chunk_signature_matches, chunk_text, helper_hash, identity,
    read_snapshot, record_signature, scan_limit, stored_helper,
};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    if q.len() > 512 || q.trim().is_empty() || !(1..=max_limit).contains(&limit) {
        bail!("query must be 1..512 bytes and limit 1..{max_limit}");
    }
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
    search_resolved_with_max(c, q, limit, crate::MAX_INTERNAL_LIMIT, f, &models)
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
    check_request_with_max(q, limit, max_limit, recipes.len())?;
    check_recipes(c, recipes)?;
    let structured = f.has_record_filters();
    let eligible = crate::records::eligible(c, f)?;
    // 1. lexical shortlist: chunks (Tantivy, FTS5 fallback) and structured records
    let (visible, private) = crate::store::public_chunk_filter(c, f.only.as_ref())?;
    let only = visible.as_ref().or(f.only.as_ref());
    let lex = lexical_shortlist(c, q, f, only, &private)?;
    // 2. query vectors, one per model (resident helpers; multiple cache misses encode in parallel)
    let qvecs = query_vectors(recipes, q)?;
    // 3. Score every vector only when each model fits. Otherwise rescore lexical and RaBitQ candidates.
    let scan = scans_every_vector(c, recipes.iter().map(|r| r.1.as_str()))?;
    let keep = |kind: &str, id: i64| match kind {
        "record" => eligible.as_ref().is_none_or(|ids| ids.contains(&id)),
        _ => !structured && only.is_none_or(|o| o.contains(&id)) && !private.contains(&id),
    };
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
    let (results, records) = build_answer(c, &ranked, &cands, f, limit)?;
    Ok(json!({
        "mode":"hybrid_cc","results":crate::store::lean(results),"records":records,"trust":crate::store::TRUST,
        "strategy":if scan {"full_dense_scan"} else {"lexical_shortlist"},"candidates":cands.len(),"with_vectors":with_vectors
    }))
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
    only: Option<&HashSet<i64>>,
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
    let mut lex: FxHashMap<(u8, i64), f64> = FxHashMap::default();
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
    qvecs: &[Vec<f64>],
    lex: &FxHashMap<(u8, i64), f64>,
    scan: bool,
    keep: impl Fn(&str, i64) -> bool,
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
    lex_order.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut wanted: Vec<(u8, i64)> = lex_order.iter().take(2 * POOL).map(|(k, _)| *k).collect();
    wanted.extend(dense.top(POOL));
    wanted.sort();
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
        "SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE c.id IN (SELECT value FROM json_each(?1)) AND {public} AND s.status='indexed'"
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
                if s != record_signature(sha, revision) {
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
    let mut cands: Vec<Cand> = Vec::new();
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
) -> Result<(Vec<Value>, Vec<Value>)> {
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
    let mut fresh = crate::store::FreshnessCache::new();
    let mut hits: HashMap<i64, crate::store::HitFields> = HashMap::new();
    let mut hydrated_up_to = 0usize;

    for (pos, (i, score)) in ranked.iter().enumerate() {
        if results.len() + records.len() >= limit {
            break;
        }
        let cand = &cands[*i];
        let mut v = if cand.kind == 1 {
            record_map
                .remove(&cand.id)
                .ok_or_else(|| anyhow::Error::from(rusqlite::Error::QueryReturnedNoRows))?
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
            crate::store::cached_hit_fields(fields, false, &mut fresh)?
        };
        v["fusion_score"] = json!(score);
        if let Some(c) = cand.dense_cos
            && c.is_finite()
        {
            v["dense_cosine"] = json!(c);
        }
        if cand.kind == 1 {
            records.push(v)
        } else {
            results.push(v)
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
    if !scans_every_vector(c, model_identities.iter().map(String::as_str))? {
        return Ok(HashMap::new());
    }
    let mats = model_identities
        .iter()
        .map(|id| matrix(c, id))
        .collect::<Result<Vec<_>>>()?;
    if mats.iter().any(|m| m.keys.is_empty() || m.dim == 0) {
        return Ok(HashMap::new());
    }
    let v = verified(c, &model_identities[0], &mats[0])?;
    let m0 = &mats[0];

    let resolve = |chunk_id: i64| -> Option<Vec<usize>> {
        let i0 = m0.keys.binary_search(&(0, chunk_id)).ok()?;
        if !v.current[i0] {
            return None;
        }
        let sig0 = &m0.sigs[i0];
        let mut indices = Vec::with_capacity(mats.len());
        indices.push(i0);
        for m in &mats[1..] {
            let j = m.keys.binary_search(&(0, chunk_id)).ok()?;
            if m.sigs[j] != *sig0 {
                return None;
            }
            indices.push(j);
        }
        Some(indices)
    };

    let mut cand_ids: Vec<i64> = candidates.iter().copied().collect();
    cand_ids.sort_unstable();
    let cand_rows: Vec<(i64, Vec<usize>)> = cand_ids
        .into_iter()
        .filter_map(|cid| resolve(cid).map(|idx| (cid, idx)))
        .collect();
    if cand_rows.is_empty() {
        return Ok(HashMap::new());
    }

    let inv_models = 1.0 / (mats.len() as f64);
    let mut out: HashMap<i64, Vec<(i64, f64)>> = HashMap::new();
    for &tid in targets {
        let Some(t_idx) = resolve(tid) else {
            continue;
        };
        let mut hits: Vec<(i64, f64)> = Vec::new();
        for (cid, c_idx) in &cand_rows {
            if *cid == tid {
                continue;
            }
            let mut sum = 0.0f64;
            for (m, (&ti, &ci)) in mats.iter().zip(t_idx.iter().zip(c_idx.iter())) {
                let t_row = &m.q[ti * m.dim..(ti + 1) * m.dim];
                let c_row = &m.q[ci * m.dim..(ci + 1) * m.dim];
                let cos = ((dot_i8(t_row, c_row) as f64)
                    * (m.scale[ti] as f64 * m.scale[ci] as f64))
                    .clamp(-1.0, 1.0);
                sum += cos;
            }
            let mean = sum * inv_models;
            if mean > min_cosine {
                hits.push((*cid, mean));
            }
        }
        if !hits.is_empty() {
            hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
            hits.truncate(limit);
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
    };
    use rusqlite::{Connection, params};
    use serde_json::Value;
    use std::collections::HashSet;
    use std::path::PathBuf;

    /// #152: requests on two models at once (one lock per model) give exactly the vectors sequential calls give.
    #[test]
    fn concurrent_queries_on_two_models_match_sequential_ones() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models");
        let models = [root.join("minilm"), root.join("e5-small")];
        if models.iter().any(|m| !m.join("manifest.json").is_file()) {
            return; // models are not in a fresh checkout; the root crate's tests cover the CLI path
        }
        let texts = vec!["checkpoint latency and concurrent readers".to_string()];
        let want: Vec<Vec<f64>> = models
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
}
