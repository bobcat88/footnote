//! Dense scores from the resident matrices or the lexical shortlist, and their fusion with BM25.
use super::*;

/// The blended dense score of every entry that has a current vector in every model: per model the cosines are z-scored over those
/// entries, then averaged. `z` is NaN where an entry has no usable vector (missing from a model, other signature, filtered out).
/// Keys are sorted, so a lookup is a binary search and a query never builds a hash map over the corpus.
pub(super) enum DenseMeta {
    Matrix(Arc<Matrix>),
    Owned(Box<OwnedMeta>),
}
/// The shortlist's keys (sorted) and the signature each matched row had in the first model (empty when unmatched).
pub(super) struct OwnedMeta {
    pub(super) keys: Vec<(u8, i64)>,
    pub(super) sigs: Vec<Box<str>>,
}
impl DenseMeta {
    pub(super) fn keys(&self) -> &[(u8, i64)] {
        match self {
            DenseMeta::Matrix(m) => &m.keys,
            DenseMeta::Owned(o) => &o.keys,
        }
    }
    pub(super) fn sig(&self, i: usize) -> &str {
        match self {
            DenseMeta::Matrix(m) => &m.sigs[i],
            DenseMeta::Owned(o) => &o.sigs[i],
        }
    }
}

pub(super) struct Dense {
    pub(super) meta: DenseMeta,
    pub(super) z: Vec<f64>,
    /// Mean raw cosine similarity across models (NaN when invalid), used for optional relevance floors (#356).
    pub(super) cos: Vec<f64>,
}
impl Dense {
    #[allow(dead_code)]
    pub(super) fn blend(meta: DenseMeta, cos: Vec<Vec<f32>>) -> Dense {
        let equal = vec![1.0 / cos.len().max(1) as f64; cos.len()];
        Self::blend_weighted(meta, cos, &equal)
    }

    /// Blend per-model cosines using `z_weights` for standardized ranking while keeping `Dense::cos`
    /// as the unweighted cross-model mean so configured cosine floors stay calibrated (#398).
    pub(super) fn blend_weighted(meta: DenseMeta, cos: Vec<Vec<f32>>, z_weights: &[f64]) -> Dense {
        let len = meta.keys().len();
        let mut z = vec![0.0; len];
        let mut mean_cos = vec![0.0; len];
        let inv_models = 1.0 / cos.len().max(1) as f64;
        for (mi, per_model) in cos.iter().enumerate() {
            let w = z_weights.get(mi).copied().unwrap_or(inv_models);
            if w == 0.0 {
                for ((zi, ci), &c) in z.iter_mut().zip(&mut mean_cos).zip(per_model) {
                    if c.is_nan() {
                        *zi = f64::NAN;
                    }
                    *ci += c as f64 * inv_models; // NaN stays NaN
                }
                continue;
            }
            // Two-pass mean/variance avoids allocating an up-to-SCAN_LIMIT Vec<f64> per model per query (#355).
            let (mut count, mut sum) = (0usize, 0.0f64);
            for &c in per_model {
                if !c.is_nan() {
                    count += 1;
                    sum += c as f64;
                }
            }
            let n = count.max(1) as f64;
            let mean = sum / n;
            let mut var_sum = 0.0f64;
            for &c in per_model {
                if !c.is_nan() {
                    let d = c as f64 - mean;
                    var_sum += d * d;
                }
            }
            let var = var_sum / n;
            let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
            for ((zi, ci), &c) in z.iter_mut().zip(&mut mean_cos).zip(per_model) {
                *zi += (c as f64 - mean) / sd * w; // NaN stays NaN
                *ci += c as f64 * inv_models; // NaN stays NaN
            }
        }
        Dense {
            meta,
            z,
            cos: mean_cos,
        }
    }
    /// Exact: score every stored vector of every model (eligible entries only).
    /// With `verified`, only entries that are live and whose vector matches their text are scored; the other models must then
    /// carry the same signature, so they match the text too.
    #[allow(dead_code)]
    pub(super) fn scan(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
    ) -> Dense {
        Self::scan_with_dot(mats, qvecs, verified, keep, dot_kernel())
    }

    pub(super) fn scan_weighted(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
        z_weights: &[f64],
    ) -> Dense {
        Self::scan_with_options_weighted(
            mats,
            qvecs,
            verified,
            keep,
            dot_kernel(),
            PARALLEL_SCAN_THRESHOLD,
            PARALLEL_SCAN_MAX_THREADS,
            Some(z_weights),
        )
    }

    #[allow(dead_code)]
    pub(super) fn scan_with_dot(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
        dot: fn(&[i8], &[i8]) -> i32,
    ) -> Dense {
        Self::scan_with_options(
            mats,
            qvecs,
            verified,
            keep,
            dot,
            PARALLEL_SCAN_THRESHOLD,
            PARALLEL_SCAN_MAX_THREADS,
        )
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    pub(super) fn scan_with_options(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
        dot: fn(&[i8], &[i8]) -> i32,
        parallel_threshold: usize,
        max_threads: usize,
    ) -> Dense {
        Self::scan_with_options_weighted(
            mats,
            qvecs,
            verified,
            keep,
            dot,
            parallel_threshold,
            max_threads,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn scan_with_options_weighted(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
        dot: fn(&[i8], &[i8]) -> i32,
        parallel_threshold: usize,
        max_threads: usize,
        z_weights: Option<&[f64]>,
    ) -> Dense {
        let m0 = &mats[0];
        let n = m0.keys.len();
        let mut cos: Vec<Vec<f32>> = Vec::with_capacity(mats.len());
        let mut valid: Vec<bool> = m0
            .keys
            .iter()
            .enumerate()
            .map(|(i, (kind, id))| {
                verified.is_none_or(|v| v.current[i])
                    && keep(if *kind == 1 { "record" } else { "chunk" }, *id)
            })
            .collect();
        let threads = if n >= parallel_threshold && max_threads > 1 {
            std::thread::available_parallelism()
                .map_or(1, |p| p.get())
                .min(max_threads)
                .min(n)
        } else {
            1
        };
        for (mi, (m, qv)) in mats.iter().zip(qvecs).enumerate() {
            let (qi, q_scale) = quantize_query(qv);
            let mut v = vec![f32::NAN; n];
            // Sorted unique keys fast-path: O(1) cursor on aligned/shifted layouts, galloping fallback for gaps,
            // and binary_search fallback if an out-of-order synthetic matrix is passed in tests (#206).
            let cursor_mode = mi > 0
                && m0.keys.windows(2).all(|w| w[0] < w[1])
                && m.keys.windows(2).all(|w| w[0] < w[1]);
            let score_range = |start: usize, v_chunk: &mut [f32], valid_chunk: &mut [bool]| {
                let mut cursor: Option<usize> = None;
                for (offset, (out, ok)) in
                    v_chunk.iter_mut().zip(valid_chunk.iter_mut()).enumerate()
                {
                    if !*ok {
                        continue;
                    }
                    let i = start + offset;
                    let j = if mi == 0 {
                        Some(i)
                    } else if cursor_mode {
                        let key = m0.keys[i];
                        let pos = match cursor {
                            Some(c) if m.keys.get(c) == Some(&key) => c,
                            _ if m.keys.get(i) == Some(&key) => i,
                            Some(mut c) => {
                                let mut steps = 0usize;
                                while c < m.keys.len() && m.keys[c] < key && steps < 8 {
                                    c += 1;
                                    steps += 1;
                                }
                                if c < m.keys.len() && m.keys[c] < key {
                                    c + m.keys[c..].partition_point(|k| *k < key)
                                } else {
                                    c
                                }
                            }
                            None => m.keys.partition_point(|k| *k < key),
                        };
                        if m.keys.get(pos) == Some(&key) {
                            cursor = Some(pos + 1);
                            Some(pos)
                        } else {
                            cursor = Some(pos);
                            None
                        }
                    } else {
                        m.keys.binary_search(&m0.keys[i]).ok()
                    };
                    match j {
                        Some(j) if m.sigs[j] == m0.sigs[i] => {
                            let row = &m.q[j * m.dim..(j + 1) * m.dim];
                            *out = (dot(row, &qi) as f32) * (m.scale[j] * q_scale);
                        }
                        _ => *ok = false,
                    }
                }
            };
            if threads > 1 {
                let chunk_size = n.div_ceil(threads);
                std::thread::scope(|s| {
                    let mut v_chunks = v.chunks_mut(chunk_size);
                    let mut valid_chunks = valid.chunks_mut(chunk_size);
                    let first_v = v_chunks.next();
                    let first_valid = valid_chunks.next();
                    let mut start = chunk_size;
                    for (vc, okc) in v_chunks.zip(valid_chunks) {
                        let chunk_start = start;
                        start += vc.len();
                        s.spawn(move || score_range(chunk_start, vc, okc));
                    }
                    if let (Some(vc), Some(okc)) = (first_v, first_valid) {
                        score_range(0, vc, okc);
                    }
                });
            } else {
                score_range(0, &mut v, &mut valid);
            }
            cos.push(v);
        }
        for v in &mut cos {
            for (c, ok) in v.iter_mut().zip(&valid) {
                if !ok {
                    *c = f32::NAN;
                }
            }
        }
        match z_weights {
            Some(w) => Dense::blend_weighted(DenseMeta::Matrix(Arc::clone(m0)), cos, w),
            None => Dense::blend(DenseMeta::Matrix(Arc::clone(m0)), cos),
        }
    }
    /// Large corpora: only the lexical shortlist is scored, from vectors fetched in batched `IN (...)` queries (#207).
    #[allow(dead_code)]
    pub(super) fn shortlist(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[Vec<f64>],
        lex: &HashMap<(u8, i64), f64>,
    ) -> Result<Dense> {
        let equal = vec![1.0 / recipes.len().max(1) as f64; recipes.len()];
        Self::shortlist_weighted(c, recipes, qvecs, lex, &equal)
    }

    pub(super) fn shortlist_weighted(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[Vec<f64>],
        lex: &HashMap<(u8, i64), f64>,
        z_weights: &[f64],
    ) -> Result<Dense> {
        const SHORTLIST_BATCH: usize = 250;
        let mut keys: Vec<(u8, i64)> = lex.keys().cloned().collect();
        keys.sort();
        let mut sigs: Vec<Box<str>> = vec![Box::from(""); keys.len()];
        let mut cos: Vec<Vec<f32>> = vec![vec![f32::NAN; keys.len()]; recipes.len()];
        let mut ok = vec![true; keys.len()];
        let chunk_end = keys.partition_point(|&(k, _)| k == 0);
        let mut full_stmt: Option<rusqlite::CachedStatement<'_>> = None;
        for (mi, ((_, identity, _), qv)) in recipes.iter().zip(qvecs).enumerate() {
            let (qi, q_scale) = quantize_query(qv);
            for (kind_name, range) in [("chunk", 0..chunk_end), ("record", chunk_end..keys.len())] {
                let active: Vec<usize> = range.filter(|&i| ok[i]).collect();
                for batch in active.chunks(SHORTLIST_BATCH) {
                    let mut matched = vec![false; batch.len()];
                    let mut process_row = |id: i64, sig: &str, blob: &[u8]| -> Result<()> {
                        let Ok(pos) = batch.binary_search_by_key(&id, |&idx| keys[idx].1) else {
                            return Ok(());
                        };
                        let i = batch[pos];
                        if mi != 0 && *sigs[i] != *sig {
                            ok[i] = false;
                            return Ok(());
                        }
                        let scale = check_blob(blob)?;
                        if blob.len() != 4 + qi.len() {
                            bail!("query vector has the wrong dimension");
                        }
                        if mi == 0 {
                            sigs[i] = sig.into();
                        }
                        matched[pos] = true;
                        let dot = dot_i8(blob_i8(blob), &qi);
                        cos[mi][i] = (dot as f32) * (scale * q_scale);
                        Ok(())
                    };
                    let mut query_batch = |stmt: &mut rusqlite::CachedStatement<'_>| -> Result<()> {
                        let mut params_vec: Vec<&dyn rusqlite::ToSql> =
                            Vec::with_capacity(2 + batch.len());
                        params_vec.push(identity);
                        params_vec.push(&kind_name);
                        for &idx in batch {
                            params_vec.push(&keys[idx].1);
                        }
                        let mut rows = stmt.query(rusqlite::params_from_iter(params_vec))?;
                        while let Some(r) = rows.next()? {
                            process_row(
                                r.get(0)?,
                                r.get_ref(1)?.as_str()?,
                                r.get_ref(2)?.as_blob()?,
                            )?;
                        }
                        Ok(())
                    };
                    if batch.len() == SHORTLIST_BATCH {
                        let stmt = match full_stmt.as_mut() {
                            Some(s) => s,
                            None => full_stmt.insert(prepare_shortlist(c, SHORTLIST_BATCH)?),
                        };
                        query_batch(stmt)?;
                    } else {
                        query_batch(&mut prepare_shortlist(c, batch.len())?)?;
                    }
                    for (pos, &idx) in batch.iter().enumerate() {
                        if !matched[pos] {
                            ok[idx] = false;
                        }
                    }
                }
            }
        }
        for v in &mut cos {
            for (c, good) in v.iter_mut().zip(&ok) {
                if !good {
                    *c = f32::NAN;
                }
            }
        }
        Ok(Dense::blend_weighted(
            DenseMeta::Owned(Box::new(OwnedMeta { keys, sigs })),
            cos,
            z_weights,
        ))
    }
    pub(super) fn get(&self, key: &(u8, i64)) -> Option<(f64, f64, &str)> {
        let i = self.meta.keys().binary_search(key).ok()?;
        (!self.z[i].is_nan()).then(|| (self.z[i], self.cos[i], self.meta.sig(i)))
    }
    /// The `n` best keys by blended score (ties by key).
    pub(super) fn top(&self, n: usize) -> Vec<(u8, i64)> {
        let keys = self.meta.keys();
        let mut idx: Vec<usize> = (0..keys.len()).filter(|i| !self.z[*i].is_nan()).collect();
        let cmp = |a: &usize, b: &usize| {
            self.z[*b]
                .total_cmp(&self.z[*a])
                .then(keys[*a].cmp(&keys[*b]))
        };
        if idx.len() > n {
            idx.select_nth_unstable_by(n, cmp);
            idx.truncate(n);
        }
        idx.sort_by(cmp);
        idx.into_iter().map(|i| keys[i]).collect()
    }
}

// ------------------------------------------------------------------ fusion
#[derive(Debug, Clone)]
pub(super) struct Cand {
    pub(super) kind: u8, // 0 chunk, 1 record
    pub(super) id: i64,
    pub(super) lex: Option<f64>,
    pub(super) dense: Option<f64>, // blended z-score over the shortlist, None when any model has no current vector
    pub(super) dense_cos: Option<f64>, // mean raw cosine across models, None when any model has no current vector
}
pub(super) fn zscore_stats<I>(len: usize, values: impl Fn() -> I) -> (f64, f64)
where
    I: Iterator<Item = f64>,
{
    if len == 0 {
        return (0.0, 1.0);
    }
    let n = len as f64;
    let mean = values().sum::<f64>() / n;
    let var = values()
        .map(|x| {
            let d = x - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
    (mean, sd)
}
#[cfg(test)]
pub(super) fn zscore(values: &[f64]) -> Vec<f64> {
    if values.is_empty() {
        return vec![];
    }
    let (mean, sd) = zscore_stats(values.len(), || values.iter().copied());
    values.iter().map(|x| (x - mean) / sd).collect()
}
/// Keep the `n` first entries of `v` under `cmp`, sorted: select the prefix in O(len), then sort only that prefix.
pub(super) fn top_sorted<T>(
    v: &mut Vec<T>,
    n: usize,
    cmp: impl Fn(&T, &T) -> std::cmp::Ordering + Copy,
) {
    if n == 0 {
        v.clear();
    } else if v.len() > n {
        v.select_nth_unstable_by(n - 1, cmp);
        v.truncate(n);
    }
    v.sort_unstable_by(cmp);
}

/// Convex combination of z-scored BM25 and z-scored dense similarity over their own top `pool`, best first.
/// Without any lexical match the dense order decides; without any dense score the lexical order does.
pub(super) fn fuse(cands: &[Cand], pool: usize, alpha: f64) -> Vec<(usize, f64)> {
    // The candidate index is the last tie-break, so the unstable select/sort below order exactly like the stable full sort did.
    let order = |a: &(usize, f64), b: &(usize, f64)| {
        b.1.total_cmp(&a.1)
            .then(cands[a.0].kind.cmp(&cands[b.0].kind))
            .then(cands[a.0].id.cmp(&cands[b.0].id))
            .then(a.0.cmp(&b.0))
    };
    let mut lex: Vec<(usize, f64)> = cands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.lex.filter(|l| *l > 0.0).map(|l| (i, l)))
        .collect();
    let mut den: Vec<(usize, f64)> = cands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.dense.map(|d| (i, d)))
        .collect();
    top_sorted(&mut lex, pool, order);
    top_sorted(&mut den, pool, order);
    if lex.is_empty() {
        return den;
    }
    if den.is_empty() {
        return lex;
    }
    // Zero-allocation z-score stats + direct-indexed buffer instead of 4 temporary Vec<f64> + HashMap (#355).
    let (mean_l, sd_l) = zscore_stats(lex.len(), || lex.iter().map(|x| x.1));
    let (mean_d, sd_d) = zscore_stats(den.len(), || den.iter().map(|x| x.1));
    let mut floor_l = f64::INFINITY;
    for &(_, v) in &lex {
        floor_l = floor_l.min((v - mean_l) / sd_l);
    }
    // No keyword hit sits one sd below the weakest hit, so a single or tied hit keeps an edge over candidates without the
    // words (#666).
    floor_l -= 1.0;
    let mut floor_d = f64::INFINITY;
    for &(_, v) in &den {
        floor_d = floor_d.min((v - mean_d) / sd_d);
    }
    floor_d -= 1e-9;

    let mut slots = vec![(false, floor_d, floor_l); cands.len()];
    for &(i, v) in &lex {
        slots[i].0 = true;
        slots[i].2 = (v - mean_l) / sd_l;
    }
    for &(i, v) in &den {
        slots[i].0 = true;
        slots[i].1 = (v - mean_d) / sd_d;
    }
    let mut out: Vec<(usize, f64)> = Vec::with_capacity(lex.len().max(den.len()));
    for (i, &(seen, d, l)) in slots.iter().enumerate() {
        if seen {
            out.push((i, alpha * d + (1.0 - alpha) * l));
        }
    }
    out.sort_by(order);
    out
}
