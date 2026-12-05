//! Hybrid search over the stored vectors, model resolution and chunk similarity.
use super::*;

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
    let visible = crate::store::public_chunk_filter(c, f.only.as_ref())?;
    let only = visible.as_ref().or(f.only.as_ref());
    let private = crate::store::personal_chunk_ids(c)?;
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
    let public = crate::store::public_chunk_sql();
    let mut with_vectors = 0usize;
    // Validate all shortlist entries in bounded queries and retain chunk columns for winner construction.
    let chunk_ids: Vec<i64> = wanted
        .iter()
        .filter(|(kind, _)| *kind == 0)
        .map(|(_, id)| *id)
        .collect();
    let mut candidate_hits = HashMap::with_capacity(chunk_ids.len());
    let mut stale_vectors = HashSet::new();
    for batch in chunk_ids.chunks(250) {
        let placeholders = std::iter::repeat_n("?", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = c.prepare(&format!(
            "{} WHERE c.id IN ({placeholders}) AND s.status='indexed' AND {public}",
            crate::store::HIT
        ))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(batch.iter()))?;
        while let Some(row) = rows.next()? {
            let hit = crate::store::HitFields::from_row(row)?;
            if verified
                .as_ref()
                .is_some_and(|v| !v.chunks.contains(&hit.id))
            {
                continue;
            }
            if verified.is_none()
                && let Some((_, _, sig)) = dense.get(&(0, hit.id))
            {
                let text = chunk_text(&hit.heading, &hit.text);
                if chunk_signature(&text) != sig
                    && old_chunk_signature(&hit.sha, hit.revision, &text) != sig
                {
                    stale_vectors.insert((0, hit.id));
                }
            }
            candidate_hits.insert(hit.id, hit);
        }
    }
    let record_ids: Vec<i64> = wanted
        .iter()
        .filter(|(kind, _)| *kind == 1)
        .map(|(_, id)| *id)
        .collect();
    let mut live_records = HashSet::with_capacity(record_ids.len());
    for batch in record_ids.chunks(250) {
        let placeholders = std::iter::repeat_n("?", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = c.prepare(&format!(
            "SELECT id,payload_sha256,revision FROM records WHERE id IN ({placeholders})"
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
                let signature = format!("{}:{}", row.get::<_, String>(1)?, row.get::<_, i64>(2)?);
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
            crate::records::get(c, cand.id, false)?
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
