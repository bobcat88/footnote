//! Hybrid search over the stored vectors, model resolution and chunk similarity.
use super::cache::{matrix, matrix_with_fp, verified, verified_with_fp};
use super::fuse::{Cand, Dense, fuse};
use super::lang::model_z_weights;
use super::pool::query_vectors;
use super::quant::dot_i8;
use super::{
    ALPHA, MAX_MODELS, POOL, SHORTLIST, chunk_signature_matches, chunk_text, helper_hash, identity,
    read_snapshot, record_signature, scan_limit,
};
use crate::store::{IN_BATCH_SIZE, in_placeholders};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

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
    if q.len() > 512 || q.trim().is_empty() || !(1..=20).contains(&limit) {
        bail!("query must be 1..512 bytes and limit 1..20");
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

/// `search` with models resolved by the caller (`resolve`), so a request over many databases reads each model's files once.
/// The encoder still checks that the model it runs has the resolved identity, so a model replaced since fails the search.
pub fn search_resolved(
    c: &Connection,
    q: &str,
    limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
) -> Result<Value> {
    check_request(q, limit, recipes.len())?;
    let helper = helper_hash()?;
    for (_, identity, _) in recipes {
        let stored: String = c
            .query_row(
                "SELECT helper_sha256 FROM embedding_models WHERE identity=?1",
                [identity],
                |r| r.get(0),
            )
            .context("model not indexed; run rebuild-embeddings explicitly")?;
        if stored != helper {
            bail!("embedding recipe changed; run rebuild-embeddings");
        }
    }
    let structured = f.has_record_filters();
    let eligible = crate::records::eligible(c, f)?;
    // 1. lexical shortlist: chunks (Tantivy, FTS5 fallback) and structured records
    let expr = crate::store::match_expr(q);
    let (visible, private) = crate::store::public_chunk_filter(c, f.only.as_ref())?;
    let only = visible.as_ref().or(f.only.as_ref());
    let allowed = |id: &i64| only.is_none_or(|o| o.contains(id)) && !private.contains(id);
    let chunk_lex: Vec<(i64, f64)> = if structured {
        vec![]
    } else {
        crate::metrics::timed!(
            "search.keywords",
            crate::store::filtered_lexical_chunks(c, q, SHORTLIST, only, Some(&private))
        )?
    };
    let record_lex = crate::records::lexical_hits(c, &expr, POOL, f)?;
    let mut lex: HashMap<(u8, i64), f64> = HashMap::new();
    for (id, s) in &chunk_lex {
        lex.insert((0, *id), *s);
    }
    for (id, s) in &record_lex {
        lex.insert((1, *id), *s);
    }
    // 2. query vectors, one per model (resident helpers; multiple cache misses encode in parallel)
    let qvecs = query_vectors(recipes, q)?;
    // 3. dense scores from the stored int8 vectors. Up to SCAN_LIMIT entries every vector is scored (exact, finds paraphrases and
    //    other-language matches that share no word with the query); beyond that only the lexical shortlist is re-scored.
    let exceeds_limit: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model=?1 LIMIT 1 OFFSET ?2)",
        params![&recipes[0].1, scan_limit() as i64],
        |r| r.get(0),
    )?;
    let scan = !exceeds_limit;
    let keep = |kind: &str, id: i64| match kind {
        "record" => eligible.as_ref().is_none_or(|ids| ids.contains(&id)),
        _ => !structured && allowed(&id),
    };
    let z_weights = model_z_weights(recipes, q);
    let (dense, verified) = crate::metrics::timed!(
        "search.vectors",
        (|| -> Result<_> {
            Ok(if scan {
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
                    .zip(&qvecs)
                    .any(|(m, qv)| !m.keys.is_empty() && m.dim != qv.len())
                {
                    bail!("stored vectors do not match the model's width; rebuild embeddings");
                }
                // Liveness and signatures are checked once per corpus state, not per candidate per search (#670).
                let v = verified_with_fp(c, &recipes[0].1, &mats[0], fp0)?;
                let dense = Dense::scan_weighted(
                    &mats,
                    &qvecs,
                    Some(&v),
                    |kind, id| keep(kind, id),
                    &z_weights,
                );
                (dense, Some(v))
            } else {
                (
                    Dense::shortlist_weighted(c, recipes, &qvecs, &lex, &z_weights)?,
                    None,
                )
            })
        })()
    )?;
    // 4. candidates: the lexical shortlist plus the best dense entries, each checked against the live source and its signature
    // Only the best lexical entries can reach the fusion (it keeps the top POOL by score); twice that many are checked so that
    // entries dropped as stale or deleted are replaced by the next ones. Validating the whole shortlist cost one query and one hash each.
    let mut lex_order: Vec<((u8, i64), f64)> = lex.iter().map(|(k, v)| (*k, *v)).collect();
    lex_order.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut wanted: Vec<(u8, i64)> = lex_order.iter().take(2 * POOL).map(|(k, _)| *k).collect();
    wanted.extend(dense.top(POOL));
    wanted.sort();
    wanted.dedup();
    let mut cands: Vec<Cand> = Vec::new();
    let mut with_vectors = 0usize;
    // Validate all shortlist entries in bounded queries and retain chunk columns for winner construction.
    let chunk_ids: Vec<i64> = wanted
        .iter()
        .filter(|(kind, _)| *kind == 0)
        .map(|(_, id)| *id)
        .collect();
    let mut candidate_hits = crate::store::fetch_hits_by_ids(c, &chunk_ids, false)?;
    if let Some(v) = verified.as_ref() {
        candidate_hits.retain(|id, _| v.chunks.contains(id));
    }
    let mut stale_vectors = HashSet::new();
    if verified.is_none() {
        for hit in candidate_hits.values() {
            if let Some((_, _, sig)) = dense.get(&(0, hit.id)) {
                let text = chunk_text(&hit.heading, &hit.text);
                if !chunk_signature_matches(sig, &text, &hit.sha, hit.revision) {
                    stale_vectors.insert((0, hit.id));
                }
            }
        }
    }
    let record_ids: Vec<i64> = wanted
        .iter()
        .filter(|(kind, _)| *kind == 1)
        .map(|(_, id)| *id)
        .collect();
    let mut live_records = HashSet::with_capacity(record_ids.len());
    for batch in record_ids.chunks(IN_BATCH_SIZE) {
        let mut stmt = c.prepare(&format!(
            "SELECT id,payload_sha256,revision FROM records WHERE id IN ({})",
            in_placeholders(batch.len())
        ))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(batch.iter()))?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if verified.as_ref().is_some_and(|v| !v.records.contains(&id)) {
                continue;
            }
            if verified.is_none()
                && let Some((_, _, sig)) = dense.get(&(1, id))
            {
                let signature = record_signature(&row.get::<_, String>(1)?, row.get(2)?);
                if sig != signature {
                    stale_vectors.insert((1, id));
                }
            }
            live_records.insert(id);
        }
    }
    for (kind, id) in wanted {
        if (kind == 0 && !candidate_hits.contains_key(&id))
            || (kind == 1 && !live_records.contains(&id))
        {
            continue;
        }
        let d_entry = dense
            .get(&(kind, id))
            .filter(|_| !stale_vectors.contains(&(kind, id)))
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
    let ranked = fuse(&cands, POOL, ALPHA);
    // 4. build the answer: same hit shape as lexical search, de-duplicated by content
    let mut results = Vec::new();
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut cap = crate::store::PerSource::new(f.per_source);
    let mut fresh = crate::store::FreshnessCache::new();
    for (i, score) in &ranked {
        if results.len() + records.len() >= limit {
            break;
        }
        let cand = &cands[*i];
        let mut v = if cand.kind == 1 {
            crate::records::get(c, cand.id, false, None)?
        } else {
            let Some(fields) = candidate_hits.remove(&cand.id) else {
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
    Ok(json!({
        "mode":"hybrid_cc","results":crate::store::lean(results),"records":records,"trust":crate::store::TRUST,
        "strategy":if scan {"full_dense_scan"} else {"lexical_shortlist"},"candidates":cands.len(),"with_vectors":with_vectors
    }))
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
    let stored: i64 = c.query_row(
        "SELECT count(*) FROM embeddings WHERE model=?1",
        [&model_identities[0]],
        |r| r.get(0),
    )?;
    if stored == 0 || stored as usize > scan_limit() {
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
        let exceeds = |lim: i64| -> bool {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model='m' LIMIT 1 OFFSET ?1)",
                [lim],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert!(!exceeds(limit), "exactly limit rows must not exceed");
        assert!(exceeds(limit - 1), "limit rows must exceed limit - 1");
        c.execute(
            "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',X'0000803f01')",
            [limit + 1],
        )
        .unwrap();
        assert!(exceeds(limit), "limit + 1 rows must exceed limit");
    }
}
