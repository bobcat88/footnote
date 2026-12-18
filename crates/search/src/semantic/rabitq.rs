//! 1-bit RaBitQ quantized prefilter (`arXiv:2405.12497`) for corpora above `SCAN_LIMIT`.
//!
//! Uses a deterministic Fast Walsh-Hadamard Transform (FWHT) randomized orthogonal rotation
//! (two rounds of Rademacher diagonal sign flips + normalized FWHT, padded to the next power
//! of two) and packs 1-bit signs into `[u64]` words with the exact `<o_bar, o>` factor for
//! unbiased inner-product estimation via `u64::count_ones()` (POPCNT) bit-planes.

use super::quant::{blob_i8, check_blob};
use anyhow::{Result, bail};
use rusqlite::Connection;

/// Fixed seed for deterministic Rademacher sign flips (zero RNG drift across runs/platforms).
const RABITQ_SEED: u64 = 0x5261_4269_7451_3234;
/// Number of unsigned bit-planes used to quantize rotated query coordinates for POPCNT scoring.
const QUERY_BITS: usize = 6;

/// Deterministic SplitMix64 PRNG for generating Rademacher `{+1.0, -1.0}` diagonals.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_sign(&mut self) -> f64 {
        if (self.next_u64() >> 63) == 0 {
            1.0
        } else {
            -1.0
        }
    }
}

/// Deterministic FWHT-based randomized orthogonal rotator (`H_N D_2 H_N D_1`).
#[derive(Clone, Debug)]
pub(crate) struct RabitqRotator {
    dim: usize,
    padded_dim: usize,
    signs1: Vec<f64>,
    signs2: Vec<f64>,
    inv_sqrt_n: f64,
}

impl RabitqRotator {
    /// Build a deterministic rotator for input dimension `dim`, padded to `dim.next_power_of_two()`.
    pub(crate) fn new(dim: usize) -> Self {
        let padded_dim = dim.max(1).next_power_of_two();
        let mut rng = SplitMix64(RABITQ_SEED ^ (dim as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let signs1 = (0..padded_dim).map(|_| rng.next_sign()).collect();
        let signs2 = (0..padded_dim).map(|_| rng.next_sign()).collect();
        let inv_sqrt_n = 1.0 / (padded_dim as f64).sqrt();
        Self {
            dim,
            padded_dim,
            signs1,
            signs2,
            inv_sqrt_n,
        }
    }

    /// Input embedding dimension.
    pub(crate) fn dim(&self) -> usize {
        self.dim
    }

    /// Padded power-of-two dimension used by the FWHT.
    pub(crate) fn padded_dim(&self) -> usize {
        self.padded_dim
    }

    /// Number of `u64` words required per packed 1-bit code.
    pub(crate) fn words_per_row(&self) -> usize {
        self.padded_dim.div_ceil(64)
    }

    /// Apply the orthogonal rotation `H_N D_2 H_N D_1` to `v`, writing into `buf` (length `padded_dim`).
    pub(crate) fn rotate_into(&self, v: &[f64], buf: &mut [f64]) {
        debug_assert_eq!(v.len(), self.dim);
        debug_assert_eq!(buf.len(), self.padded_dim);
        for (dst, (&src, &s)) in buf.iter_mut().zip(v.iter().zip(&self.signs1)) {
            *dst = src * s;
        }
        for dst in buf[self.dim..].iter_mut() {
            *dst = 0.0;
        }
        fwht_normalized(buf, self.inv_sqrt_n);
        for (dst, &s) in buf.iter_mut().zip(&self.signs2) {
            *dst *= s;
        }
        fwht_normalized(buf, self.inv_sqrt_n);
    }

    /// Convenience wrapper returning a newly allocated rotated vector of length `padded_dim`.
    pub(crate) fn rotate(&self, v: &[f64]) -> Vec<f64> {
        let mut buf = vec![0.0; self.padded_dim];
        self.rotate_into(v, &mut buf);
        buf
    }
}

/// In-place normalized Fast Walsh-Hadamard Transform (`O(N log N)`, zero unsafe, zero indexing).
fn fwht_normalized(buf: &mut [f64], inv_sqrt_n: f64) {
    let n = buf.len();
    debug_assert!(n.is_power_of_two());
    let mut h = 1;
    while h < n {
        for chunk in buf.chunks_exact_mut(h * 2) {
            let (left, right) = chunk.split_at_mut(h);
            for (a, b) in left.iter_mut().zip(right.iter_mut()) {
                let u = *a;
                let v = *b;
                *a = u + v;
                *b = u - v;
            }
        }
        h *= 2;
    }
    for x in buf.iter_mut() {
        *x *= inv_sqrt_n;
    }
}

/// 1-bit RaBitQ code for a single vector: packed sign bits + exact `<o_bar, o>` factor.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct RabitqCode {
    pub(crate) words: Vec<u64>,
    pub(crate) o_bar_dot_o: f32,
}

#[allow(dead_code)]
impl RabitqCode {
    /// Quantize a rotated vector `o` (length `padded_dim`) into packed sign bits and `<o_bar, o>`.
    pub(crate) fn from_rotated(o: &[f64]) -> Self {
        let words_len = o.len().div_ceil(64);
        let mut words = vec![0u64; words_len];
        let (o_bar_dot_o, _) = encode_rotated_into(o, &mut words);
        Self { words, o_bar_dot_o }
    }
}

/// Encode a rotated vector `o` into `words_out` (zero-initialized by caller or overwritten)
/// and return `(<o_bar, o>, (2 * o_ones - padded_dim) / <o_bar, o>)`.
fn encode_rotated_into(o: &[f64], words_out: &mut [u64]) -> (f32, f32) {
    words_out.fill(0);
    let norm_sq: f64 = o.iter().map(|&x| x * x).sum();
    if norm_sq <= 0.0 {
        return (0.0, 0.0);
    }
    let inv_norm = 1.0 / norm_sq.sqrt();
    let mut abs_sum = 0.0f64;
    let mut o_ones = 0i64;
    for (word, chunk) in words_out.iter_mut().zip(o.chunks(64)) {
        let mut w = 0u64;
        for (bit, &val) in chunk.iter().enumerate() {
            let u = val * inv_norm;
            if u >= 0.0 {
                w |= 1u64 << bit;
                abs_sum += u;
                o_ones += 1;
            } else {
                abs_sum -= u;
            }
        }
        *word = w;
    }
    let factor = (abs_sum / (o.len() as f64).sqrt()) as f32;
    let base_over_factor = if factor > 0.0 {
        let base_sum = 2 * o_ones - (o.len() as i64);
        ((base_sum as f64) / (factor as f64)) as f32
    } else {
        0.0
    };
    (factor, base_over_factor)
}

/// Exact Cauchy-Schwarz lower and upper bounds on `<o, q'>` for a unit vector `o`
/// given `<o_bar, o>`, `<o_bar, q'>`, and `||q'||_2` (`arXiv:2405.12497`).
#[allow(dead_code)]
pub(crate) fn cauchy_schwarz_bounds(o_bar_dot_o: f32, o_bar_dot_q: f32, q_norm: f32) -> (f32, f32) {
    let center = o_bar_dot_o * o_bar_dot_q;
    let e_perp = (1.0 - o_bar_dot_o * o_bar_dot_o).max(0.0).sqrt();
    let q_perp = (q_norm * q_norm - o_bar_dot_q * o_bar_dot_q)
        .max(0.0)
        .sqrt();
    let err = e_perp * q_perp;
    (center - err, center + err)
}

/// Pre-quantized query bit-planes for fast `u64::count_ones()` (POPCNT) scoring.
struct QuantizedQuery {
    words_per_row: usize,
    inv_sqrt_n: f64,
    q_min: f64,
    delta: f64,
    planes: Vec<u64>,
    plane_popcnt: [i64; QUERY_BITS],
}

impl QuantizedQuery {
    fn from_rotated(q: &[f64]) -> Option<Self> {
        let norm_sq: f64 = q.iter().map(|&x| x * x).sum();
        if norm_sq <= 0.0 {
            return None;
        }
        let inv_norm = 1.0 / norm_sq.sqrt();
        let padded_dim = q.len();
        let words_per_row = padded_dim.div_ceil(64);
        let inv_sqrt_n = 1.0 / (padded_dim as f64).sqrt();

        let mut q_min = f64::INFINITY;
        let mut q_max = f64::NEG_INFINITY;
        for &val in q {
            let u = val * inv_norm;
            q_min = q_min.min(u);
            q_max = q_max.max(u);
        }
        let span = q_max - q_min;
        let levels = ((1u32 << QUERY_BITS) - 1) as f64;
        let delta = if span > 1e-12 { span / levels } else { 0.0 };
        let inv_delta = if delta > 0.0 { 1.0 / delta } else { 0.0 };

        let mut planes = vec![0u64; QUERY_BITS * words_per_row];
        let mut plane_popcnt = [0i64; QUERY_BITS];

        for (wi, chunk) in q.chunks(64).enumerate() {
            for (bit, &val) in chunk.iter().enumerate() {
                let u = val * inv_norm;
                let code = if delta > 0.0 {
                    ((u - q_min) * inv_delta).round().clamp(0.0, levels) as u32
                } else {
                    0
                };
                for (b, pop) in plane_popcnt.iter_mut().enumerate() {
                    if ((code >> b) & 1) != 0 {
                        planes[b * words_per_row + wi] |= 1u64 << bit;
                        *pop += 1;
                    }
                }
            }
        }

        Some(Self {
            words_per_row,
            inv_sqrt_n,
            q_min,
            delta,
            planes,
            plane_popcnt,
        })
    }

    /// Estimate `<o, q'>` using the unbiased RaBitQ inner-product estimator `<o_bar, q'> / <o_bar, o>`,
    /// with `(2 * o_ones - padded_dim) / <o_bar, o>` precomputed at index build time.
    #[inline]
    fn estimate_ip(&self, o_words: &[u64], o_bar_dot_o: f32, base_over_o_bar_dot_o: f32) -> f32 {
        if o_bar_dot_o <= 0.0 {
            return f32::NEG_INFINITY;
        }

        let mut weighted_sum = 0i64;
        for (b, (&q_pop, q_plane)) in self
            .plane_popcnt
            .iter()
            .zip(self.planes.chunks_exact(self.words_per_row))
            .enumerate()
        {
            let mut and_ones = 0i64;
            for (&ow, &qw) in o_words.iter().zip(q_plane.iter()) {
                and_ones += (ow & qw).count_ones() as i64;
            }
            let signed_sum = 2 * and_ones - q_pop;
            weighted_sum += signed_sum << b;
        }

        let base_term = self.q_min * (base_over_o_bar_dot_o as f64);
        let weighted_term = (self.delta * (weighted_sum as f64)) / (o_bar_dot_o as f64);
        ((base_term + weighted_term) * self.inv_sqrt_n) as f32
    }
}

/// Compact resident 1-bit RaBitQ index for prefiltering corpora above `SCAN_LIMIT`.
pub(crate) struct RabitqIndex {
    dim: usize,
    words_per_row: usize,
    keys: Vec<(u8, i64)>,
    words: Vec<u64>,
    o_bar_dot_o: Vec<f32>,
    base_over_o_bar_dot_o: Vec<f32>,
    rotator: RabitqRotator,
}

impl RabitqIndex {
    /// Build a `RabitqIndex` from `(key, unit_vector)` pairs.
    #[cfg(test)]
    pub(crate) fn build_from_vectors(dim: usize, rows: &[((u8, i64), Vec<f64>)]) -> Result<Self> {
        if dim == 0 {
            bail!("rabitq dimension must be positive");
        }
        let rotator = RabitqRotator::new(dim);
        let words_per_row = rotator.words_per_row();
        let mut keys = Vec::with_capacity(rows.len());
        let mut words = vec![0u64; rows.len() * words_per_row];
        let mut o_bar_dot_o = Vec::with_capacity(rows.len());
        let mut base_over_o_bar_dot_o = Vec::with_capacity(rows.len());
        let mut rot_buf = vec![0.0; rotator.padded_dim()];

        for (i, (key, vec)) in rows.iter().enumerate() {
            if vec.len() != dim {
                bail!(
                    "vector dimension {} does not match index dimension {dim}",
                    vec.len()
                );
            }
            rotator.rotate_into(vec, &mut rot_buf);
            let start = i * words_per_row;
            let (factor, base_over_factor) =
                encode_rotated_into(&rot_buf, &mut words[start..start + words_per_row]);
            keys.push(*key);
            o_bar_dot_o.push(factor);
            base_over_o_bar_dot_o.push(base_over_factor);
        }

        Ok(Self {
            dim,
            words_per_row,
            keys,
            words,
            o_bar_dot_o,
            base_over_o_bar_dot_o,
            rotator,
        })
    }

    /// Stream stored int8 vectors for `identity` from SQLite directly into a compact `RabitqIndex`
    /// without allocating a full int8 `Matrix`.
    pub(crate) fn from_db(c: &Connection, identity: &str) -> Result<Self> {
        Self::from_db_with_options(
            c,
            identity,
            super::PARALLEL_SCAN_THRESHOLD,
            super::PARALLEL_SCAN_MAX_THREADS,
        )
    }

    fn from_db_with_options(
        c: &Connection,
        identity: &str,
        parallel_threshold: usize,
        max_threads: usize,
    ) -> Result<Self> {
        let has_corpus_tables: bool = c
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='chunks') AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sources') AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='records')",
            )?
            .query_row([], |r| r.get(0))?;
        let sql = if has_corpus_tables {
            "SELECT e.kind,e.id,e.vector FROM embeddings e WHERE e.model=?1 AND ((e.kind='chunk' AND EXISTS(SELECT 1 FROM chunks c JOIN sources s ON s.id=c.source_id WHERE c.id=e.id AND s.status='indexed')) OR (e.kind='record' AND EXISTS(SELECT 1 FROM records r WHERE r.id=e.id))) ORDER BY e.kind,e.id"
        } else {
            "SELECT kind,id,vector FROM embeddings WHERE model=?1 ORDER BY kind,id"
        };
        let mut stmt = c.prepare(sql)?;
        let mut rows = stmt.query([identity])?;
        let mut keys = Vec::new();
        let mut words = Vec::new();
        let mut o_bar_dot_o = Vec::new();
        let mut base_over_o_bar_dot_o = Vec::new();
        let mut rotator: Option<RabitqRotator> = None;
        let mut raw_batch: Vec<(u8, i64, Vec<u8>)> = Vec::new();

        let encode_batch = |batch: &[(u8, i64, Vec<u8>)],
                            rot: &RabitqRotator,
                            keys: &mut Vec<(u8, i64)>,
                            words: &mut Vec<u64>,
                            o_bar_dot_o: &mut Vec<f32>,
                            base_over_o_bar_dot_o: &mut Vec<f32>|
         -> Result<()> {
            if batch.is_empty() {
                return Ok(());
            }
            let wpr = rot.words_per_row();
            let base_row = keys.len();
            keys.reserve(batch.len());
            for (kind, id, _) in batch {
                keys.push((*kind, *id));
            }
            let words_start = words.len();
            words.resize(words_start + batch.len() * wpr, 0);
            o_bar_dot_o.resize(base_row + batch.len(), 0.0);
            base_over_o_bar_dot_o.resize(base_row + batch.len(), 0.0);

            let words_slice = &mut words[words_start..];
            let factors_slice = &mut o_bar_dot_o[base_row..];
            let bases_slice = &mut base_over_o_bar_dot_o[base_row..];

            let threads = if batch.len() >= parallel_threshold && max_threads > 1 {
                std::thread::available_parallelism()
                    .map_or(1, |p| p.get())
                    .min(max_threads)
                    .min(batch.len())
            } else {
                1
            };

            let encode_slice = |b_slice: &[(u8, i64, Vec<u8>)],
                                w_slice: &mut [u64],
                                f_slice: &mut [f32],
                                bof_slice: &mut [f32]|
             -> Result<()> {
                let mut f64_buf = vec![0.0; rot.dim()];
                let mut rot_buf = vec![0.0; rot.padded_dim()];
                for (i, (_, _, blob)) in b_slice.iter().enumerate() {
                    let scale = check_blob(blob)? as f64;
                    let raw = blob_i8(blob);
                    if raw.len() != rot.dim() {
                        bail!("corrupt derived vector; rebuild embeddings");
                    }
                    for (dst, &src) in f64_buf.iter_mut().zip(raw.iter()) {
                        *dst = (src as f64) * scale;
                    }
                    rot.rotate_into(&f64_buf, &mut rot_buf);
                    let (factor, base_over_factor) =
                        encode_rotated_into(&rot_buf, &mut w_slice[i * wpr..(i + 1) * wpr]);
                    f_slice[i] = factor;
                    bof_slice[i] = base_over_factor;
                }
                Ok(())
            };

            if threads > 1 {
                let chunk_size = batch.len().div_ceil(threads);
                std::thread::scope(|s| -> Result<()> {
                    let mut handles = Vec::with_capacity(threads);
                    let mut b_rest = batch;
                    let mut w_rest = words_slice;
                    let mut f_rest = factors_slice;
                    let mut bof_rest = bases_slice;
                    while !b_rest.is_empty() {
                        let take = chunk_size.min(b_rest.len());
                        let (bc, br) = b_rest.split_at(take);
                        let (wc, wr) = w_rest.split_at_mut(take * wpr);
                        let (fc, fr) = f_rest.split_at_mut(take);
                        let (bofc, bofr) = bof_rest.split_at_mut(take);
                        b_rest = br;
                        w_rest = wr;
                        f_rest = fr;
                        bof_rest = bofr;
                        if b_rest.is_empty() {
                            encode_slice(bc, wc, fc, bofc)?;
                        } else {
                            handles.push(s.spawn(move || encode_slice(bc, wc, fc, bofc)));
                        }
                    }
                    for h in handles {
                        h.join()
                            .map_err(|_| anyhow::anyhow!("rabitq build worker panicked"))??;
                    }
                    Ok(())
                })?;
            } else {
                encode_slice(batch, words_slice, factors_slice, bases_slice)?;
            }
            Ok(())
        };

        let flush_size = parallel_threshold.max(1);
        while let Some(r) = rows.next()? {
            let kind = r.get_ref(0)?.as_str()?;
            let id: i64 = r.get(1)?;
            let blob = r.get_ref(2)?.as_blob()?;
            if rotator.is_none() {
                let _ = check_blob(blob)?;
                let raw = blob_i8(blob);
                rotator = Some(RabitqRotator::new(raw.len()));
            }
            raw_batch.push((u8::from(kind == "record"), id, blob.to_vec()));
            if raw_batch.len() >= flush_size {
                if let Some(rot) = rotator.as_ref() {
                    encode_batch(
                        &raw_batch,
                        rot,
                        &mut keys,
                        &mut words,
                        &mut o_bar_dot_o,
                        &mut base_over_o_bar_dot_o,
                    )?;
                }
                raw_batch.clear();
            }
        }
        if !raw_batch.is_empty()
            && let Some(rot) = rotator.as_ref()
        {
            encode_batch(
                &raw_batch,
                rot,
                &mut keys,
                &mut words,
                &mut o_bar_dot_o,
                &mut base_over_o_bar_dot_o,
            )?;
        }

        let rot = rotator.unwrap_or_else(|| RabitqRotator::new(1));
        Ok(Self {
            dim: rot.dim(),
            words_per_row: rot.words_per_row(),
            keys,
            words,
            o_bar_dot_o,
            base_over_o_bar_dot_o,
            rotator: rot,
        })
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    #[cfg(test)]
    pub(crate) fn dim(&self) -> usize {
        self.dim
    }

    /// Bytes occupied by the packed 1-bit codes and `<o_bar, o>` factors (excluding keys).
    #[cfg(test)]
    pub(crate) fn code_bytes(&self) -> usize {
        self.words.len() * std::mem::size_of::<u64>()
            + self.o_bar_dot_o.len() * std::mem::size_of::<f32>()
            + self.base_over_o_bar_dot_o.len() * std::mem::size_of::<f32>()
    }

    /// Score all rows against `query` using POPCNT and return the top `m` `(u8, i64)` keys
    /// passing `keep`.
    pub(crate) fn top_m(
        &self,
        query: &[f64],
        m: usize,
        keep: &impl Fn(&str, i64) -> bool,
    ) -> Result<Vec<(u8, i64)>> {
        self.top_m_with_options(
            query,
            m,
            keep,
            super::PARALLEL_SCAN_THRESHOLD,
            super::PARALLEL_SCAN_MAX_THREADS,
        )
    }

    fn top_m_with_options(
        &self,
        query: &[f64],
        m: usize,
        keep: &impl Fn(&str, i64) -> bool,
        parallel_threshold: usize,
        max_threads: usize,
    ) -> Result<Vec<(u8, i64)>> {
        if self.keys.is_empty() || m == 0 {
            return Ok(Vec::new());
        }
        if query.len() != self.dim {
            bail!(
                "query vector dimension {} does not match RaBitQ index dimension {}",
                query.len(),
                self.dim
            );
        }
        let q_rot = self.rotator.rotate(query);
        let Some(qq) = QuantizedQuery::from_rotated(&q_rot) else {
            return Ok(Vec::new());
        };

        #[derive(Clone, Copy)]
        struct Entry {
            key: (u8, i64),
            est: f32,
        }
        impl PartialEq for Entry {
            fn eq(&self, other: &Self) -> bool {
                self.key == other.key && self.est.to_bits() == other.est.to_bits()
            }
        }
        impl Eq for Entry {}
        impl PartialOrd for Entry {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Entry {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                // Reverse order so BinaryHeap::peek() is the worst item in the top-m.
                other
                    .est
                    .total_cmp(&self.est)
                    .then_with(|| self.key.cmp(&other.key))
            }
        }

        let threads = if self.keys.len() >= parallel_threshold && max_threads > 1 {
            std::thread::available_parallelism()
                .map_or(1, |p| p.get())
                .min(max_threads)
                .min(self.keys.len())
        } else {
            1
        };

        let heap = if threads > 1 {
            let keep_mask: Vec<bool> = self
                .keys
                .iter()
                .map(|&(kind, id)| keep(if kind == 1 { "record" } else { "chunk" }, id))
                .collect();
            let score_masked = |keys: &[(u8, i64)],
                                factors: &[f32],
                                bases: &[f32],
                                words: &[u64],
                                mask: &[bool]|
             -> std::collections::BinaryHeap<Entry> {
                let mut heap = std::collections::BinaryHeap::with_capacity(m.min(keys.len()));
                for (((&(kind, id), (&factor, &base_over_factor)), o_words), &ok) in keys
                    .iter()
                    .zip(factors.iter().zip(bases.iter()))
                    .zip(words.chunks_exact(self.words_per_row))
                    .zip(mask.iter())
                {
                    if !ok {
                        continue;
                    }
                    let entry = Entry {
                        key: (kind, id),
                        est: qq.estimate_ip(o_words, factor, base_over_factor),
                    };
                    if heap.len() < m {
                        heap.push(entry);
                    } else if let Some(mut worst) = heap.peek_mut()
                        && entry < *worst
                    {
                        *worst = entry;
                    }
                }
                heap
            };
            let chunk_size = self.keys.len().div_ceil(threads);
            let wpr = self.words_per_row;
            std::thread::scope(|s| -> Result<std::collections::BinaryHeap<Entry>> {
                let mut handles = Vec::with_capacity(threads);
                let mut k_rest = self.keys.as_slice();
                let mut f_rest = self.o_bar_dot_o.as_slice();
                let mut b_rest = self.base_over_o_bar_dot_o.as_slice();
                let mut w_rest = self.words.as_slice();
                let mut m_rest = keep_mask.as_slice();
                let mut local_heap = None;
                while !k_rest.is_empty() {
                    let take = chunk_size.min(k_rest.len());
                    let (kc, kr) = k_rest.split_at(take);
                    let (fc, fr) = f_rest.split_at(take);
                    let (bc, br) = b_rest.split_at(take);
                    let (wc, wr) = w_rest.split_at(take * wpr);
                    let (mc, mr) = m_rest.split_at(take);
                    k_rest = kr;
                    f_rest = fr;
                    b_rest = br;
                    w_rest = wr;
                    m_rest = mr;
                    if k_rest.is_empty() {
                        local_heap = Some(score_masked(kc, fc, bc, wc, mc));
                    } else {
                        handles.push(s.spawn(move || score_masked(kc, fc, bc, wc, mc)));
                    }
                }
                let mut merged =
                    local_heap.unwrap_or_else(|| std::collections::BinaryHeap::with_capacity(m));
                for h in handles {
                    let part = h
                        .join()
                        .map_err(|_| anyhow::anyhow!("rabitq search worker panicked"))?;
                    for entry in part {
                        if merged.len() < m {
                            merged.push(entry);
                        } else if let Some(mut worst) = merged.peek_mut()
                            && entry < *worst
                        {
                            *worst = entry;
                        }
                    }
                }
                Ok(merged)
            })?
        } else {
            let mut heap = std::collections::BinaryHeap::with_capacity(m.min(self.keys.len()));
            for ((&(kind, id), (&factor, &base_over_factor)), o_words) in self
                .keys
                .iter()
                .zip(
                    self.o_bar_dot_o
                        .iter()
                        .zip(self.base_over_o_bar_dot_o.iter()),
                )
                .zip(self.words.chunks_exact(self.words_per_row))
            {
                if !keep(if kind == 1 { "record" } else { "chunk" }, id) {
                    continue;
                }
                let entry = Entry {
                    key: (kind, id),
                    est: qq.estimate_ip(o_words, factor, base_over_factor),
                };
                if heap.len() < m {
                    heap.push(entry);
                } else if let Some(mut worst) = heap.peek_mut()
                    && entry < *worst
                {
                    *worst = entry;
                }
            }
            heap
        };

        Ok(heap.into_sorted_vec().into_iter().map(|e| e.key).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::MIGRATION;
    use crate::semantic::fuse::Dense;
    use crate::semantic::quant::quantize;
    use rusqlite::params;
    use rustc_hash::FxHashMap;
    use std::path::PathBuf;

    fn unit_vec(seed: u64, dim: usize) -> Vec<f64> {
        let mut rng = SplitMix64(seed);
        let mut v: Vec<f64> = (0..dim)
            .map(|_| {
                let u = (rng.next_u64() >> 11) as f64 / ((1u64 << 53) as f64);
                u * 2.0 - 1.0
            })
            .collect();
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        for x in &mut v {
            *x /= norm;
        }
        v
    }

    fn dot(a: &[f64], b: &[f64]) -> f64 {
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }

    #[test]
    fn fwht_rotation_preserves_norms_and_inner_products() {
        let rot = RabitqRotator::new(384);
        assert_eq!(rot.padded_dim(), 512);
        assert_eq!(rot.words_per_row(), 8);

        let a = unit_vec(101, 384);
        let b = unit_vec(202, 384);
        let ra = rot.rotate(&a);
        let rb = rot.rotate(&b);

        let norm_a = ra.iter().map(|x| x * x).sum::<f64>().sqrt();
        let norm_b = rb.iter().map(|x| x * x).sum::<f64>().sqrt();
        assert!((norm_a - 1.0).abs() < 1e-12, "norm_a={norm_a}");
        assert!((norm_b - 1.0).abs() < 1e-12, "norm_b={norm_b}");

        let orig_ip = dot(&a, &b);
        let rot_ip = dot(&ra, &rb);
        assert!(
            (orig_ip - rot_ip).abs() < 1e-12,
            "orig_ip={orig_ip} rot_ip={rot_ip}"
        );
    }

    #[test]
    fn cauchy_schwarz_bounds_contain_exact_inner_product() {
        let rot = RabitqRotator::new(384);
        let q = unit_vec(999, 384);
        let rq = rot.rotate(&q);
        let q_norm = rq.iter().map(|x| x * x).sum::<f64>().sqrt() as f32;
        let inv_sqrt_n = 1.0 / (rot.padded_dim() as f64).sqrt();

        for i in 0..200 {
            let x = unit_vec(i + 1, 384);
            let rx = rot.rotate(&x);
            let code = RabitqCode::from_rotated(&rx);
            let mut o_bar_dot_q = 0.0f64;
            for (wi, chunk) in rq.chunks(64).enumerate() {
                let w = code.words[wi];
                for (bit, &qv) in chunk.iter().enumerate() {
                    let sign = if ((w >> bit) & 1) == 1 { 1.0 } else { -1.0 };
                    o_bar_dot_q += sign * inv_sqrt_n * qv;
                }
            }
            let exact_ip = dot(&x, &q) as f32;
            let (lo, hi) = cauchy_schwarz_bounds(code.o_bar_dot_o, o_bar_dot_q as f32, q_norm);
            assert!(
                exact_ip >= lo - 1e-5 && exact_ip <= hi + 1e-5,
                "exact_ip={exact_ip} outside [{lo}, {hi}] at i={i}"
            );
        }
    }

    #[test]
    fn rabitq_estimator_unbiased_and_high_recall_on_synthetic_corpus() {
        const N: usize = 2_000;
        const D: usize = 384;
        const QUERIES: usize = 25;
        const PREFILTER_M: usize = 400;

        let mut rows = Vec::with_capacity(N);
        for i in 0..N {
            rows.push(((0u8, i as i64 + 1), unit_vec(10_000 + i as u64, D)));
        }
        let idx = RabitqIndex::build_from_vectors(D, &rows).unwrap();
        assert_eq!(idx.len(), N);
        assert_eq!(idx.dim(), D);

        // Compression ratio vs int8 (`4 + 384 = 388` bytes/row).
        let int8_bytes = N * (4 + D);
        let rabitq_bytes = idx.code_bytes();
        let ratio = (int8_bytes as f64) / (rabitq_bytes as f64);
        assert!(
            ratio > 5.0,
            "expected >5x compression vs int8, got {ratio:.2}x"
        );

        // Unbiasedness check + recall@10 after exact rerank over top-M RaBitQ candidates.
        let mut est_bias_sum = 0.0f64;
        let mut est_count = 0usize;
        let mut recall_at_10_sum = 0.0f64;
        let mut recall_at_50_sum = 0.0f64;

        for qi in 0..QUERIES {
            // Plant a strong near-duplicate query from a random corpus vector + small noise.
            let target = &rows[(qi * 73) % N].1;
            let noise = unit_vec(50_000 + qi as u64, D);
            let mut q: Vec<f64> = target
                .iter()
                .zip(&noise)
                .map(|(&t, &n)| t * 0.85 + n * 0.15)
                .collect();
            let qnorm = q.iter().map(|x| x * x).sum::<f64>().sqrt();
            for x in &mut q {
                *x /= qnorm;
            }

            let q_rot = idx.rotator.rotate(&q);
            let qq = QuantizedQuery::from_rotated(&q_rot).unwrap();
            for (i, (_, v)) in rows.iter().enumerate() {
                let exact = dot(v, &q);
                let start = i * idx.words_per_row;
                let est = qq.estimate_ip(
                    &idx.words[start..start + idx.words_per_row],
                    idx.o_bar_dot_o[i],
                    idx.base_over_o_bar_dot_o[i],
                ) as f64;
                est_bias_sum += est - exact;
                est_count += 1;
            }

            let mut exact_order: Vec<((u8, i64), f64)> =
                rows.iter().map(|(k, v)| (*k, dot(v, &q))).collect();
            exact_order.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            let top_m = idx.top_m(&q, PREFILTER_M, &|_, _| true).unwrap();
            let mut reranked: Vec<((u8, i64), f64)> = top_m
                .iter()
                .map(|&k| {
                    let v = &rows[(k.1 - 1) as usize].1;
                    (k, dot(v, &q))
                })
                .collect();
            reranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            let exact_top10: Vec<(u8, i64)> =
                exact_order.iter().take(10).map(|(k, _)| *k).collect();
            let hits10 = reranked
                .iter()
                .take(10)
                .filter(|(k, _)| exact_top10.contains(k))
                .count();
            recall_at_10_sum += hits10 as f64 / 10.0;

            let exact_top50: Vec<(u8, i64)> =
                exact_order.iter().take(50).map(|(k, _)| *k).collect();
            let hits50 = reranked
                .iter()
                .take(50)
                .filter(|(k, _)| exact_top50.contains(k))
                .count();
            recall_at_50_sum += hits50 as f64 / 50.0;
        }

        let mean_bias = (est_bias_sum / (est_count as f64)).abs();
        let mean_recall_10 = recall_at_10_sum / (QUERIES as f64);
        let mean_recall_50 = recall_at_50_sum / (QUERIES as f64);
        eprintln!(
            "RaBitQ synthetic (N={N}, D={D}, M={PREFILTER_M}): compression={ratio:.2}x, mean_bias={mean_bias:.6}, recall@10={mean_recall_10:.4}, recall@50={mean_recall_50:.4}"
        );
        assert!(mean_bias < 0.01, "estimator biased: mean_bias={mean_bias}");
        assert!(
            mean_recall_10 >= 0.95,
            "recall@10={mean_recall_10:.3} below 0.95 (recall@50={mean_recall_50:.3})"
        );
        assert!(
            mean_recall_50 >= 0.90,
            "recall@50={mean_recall_50:.3} below 0.90"
        );
    }

    #[test]
    fn rabitq_codes_and_rankings_are_deterministic() {
        let rows: Vec<((u8, i64), Vec<f64>)> = (0..500)
            .map(|i| ((0u8, i + 1), unit_vec(777 + i as u64, 384)))
            .collect();
        let a = RabitqIndex::build_from_vectors(384, &rows).unwrap();
        let b = RabitqIndex::build_from_vectors(384, &rows).unwrap();
        assert_eq!(a.words, b.words);
        assert_eq!(a.o_bar_dot_o, b.o_bar_dot_o);

        let q = unit_vec(42, 384);
        assert_eq!(
            a.top_m(&q, 50, &|_, _| true).unwrap(),
            b.top_m(&q, 50, &|_, _| true).unwrap()
        );
    }

    #[test]
    fn below_scan_limit_shortlist_remains_untouched() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("small.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute("INSERT INTO embedding_models VALUES('m1','{}','h',384)", [])
            .unwrap();
        for id in 1..=5i64 {
            let v = unit_vec(id as u64, 384);
            c.execute(
                "INSERT INTO embeddings VALUES('m1','chunk',?1,'sig',?2)",
                params![id, quantize(&v)],
            )
            .unwrap();
        }
        let mut lex = FxHashMap::default();
        lex.insert((0u8, 2i64), 1.0);
        let qvecs = vec![unit_vec(1, 384)];
        let recipes = vec![(PathBuf::from("m1"), "m1".to_string(), "{}".to_string())];
        let short = Dense::shortlist(&c, &recipes, &qvecs, &lex).unwrap();
        // Pure-dense id 1 is NOT in lex and corpus is <= SCAN_LIMIT, so shortlist must not inject it.
        assert_eq!(short.top(5), vec![(0, 2)]);
        assert!(short.get(&(0, 1)).is_none());
    }

    #[test]
    fn parallel_scan_threshold_not_above_scan_limit() {
        const {
            assert!(crate::semantic::PARALLEL_SCAN_THRESHOLD <= crate::semantic::SCAN_LIMIT);
        }
    }

    #[test]
    fn rabitq_precomputed_base_term_and_parallel_top_m_match_sequential() {
        const D: usize = 384;
        const N: usize = 256;
        let rows: Vec<((u8, i64), Vec<f64>)> = (1..=N)
            .map(|i| ((0u8, i as i64), unit_vec(i as u64, D)))
            .collect();
        let idx = RabitqIndex::build_from_vectors(D, &rows).unwrap();
        let q = unit_vec(999, D);
        let q_rot = idx.rotator.rotate(&q);
        let qq = QuantizedQuery::from_rotated(&q_rot).unwrap();

        for i in 0..N {
            let o_words = &idx.words[i * idx.words_per_row..(i + 1) * idx.words_per_row];
            let factor = idx.o_bar_dot_o[i];
            let precomputed = qq.estimate_ip(o_words, factor, idx.base_over_o_bar_dot_o[i]);

            let o_ones: i64 = o_words.iter().map(|w| w.count_ones() as i64).sum();
            let base_sum = 2 * o_ones - (idx.rotator.padded_dim() as i64);
            let mut weighted_sum = 0i64;
            for (b, (&q_pop, q_plane)) in qq
                .plane_popcnt
                .iter()
                .zip(qq.planes.chunks_exact(qq.words_per_row))
                .enumerate()
            {
                let and_ones: i64 = o_words
                    .iter()
                    .zip(q_plane.iter())
                    .map(|(&ow, &qw)| (ow & qw).count_ones() as i64)
                    .sum();
                weighted_sum += (2 * and_ones - q_pop) << b;
            }
            let direct = (((qq.q_min * (base_sum as f64) + qq.delta * (weighted_sum as f64))
                * qq.inv_sqrt_n)
                / (factor as f64)) as f32;
            assert!(
                (precomputed - direct).abs() < 1e-6,
                "precomputed {precomputed} != direct {direct} at row {i}"
            );
        }

        let seq = idx
            .top_m_with_options(&q, 25, &|_, _| true, usize::MAX, 1)
            .unwrap();
        let par = idx.top_m_with_options(&q, 25, &|_, _| true, 16, 4).unwrap();
        assert_eq!(seq, par);
    }

    #[test]
    fn rabitq_from_db_parallel_matches_sequential() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute("INSERT INTO embedding_models VALUES('m1','{}','h',384)", [])
            .unwrap();
        for id in 1..=100i64 {
            let v = unit_vec(id as u64, 384);
            c.execute(
                "INSERT INTO embeddings VALUES('m1','chunk',?1,'sig',?2)",
                params![id, quantize(&v)],
            )
            .unwrap();
        }
        let seq = RabitqIndex::from_db_with_options(&c, "m1", usize::MAX, 1).unwrap();
        let par = RabitqIndex::from_db_with_options(&c, "m1", 16, 4).unwrap();
        assert_eq!(seq.keys, par.keys);
        assert_eq!(seq.words, par.words);
        assert_eq!(seq.o_bar_dot_o, par.o_bar_dot_o);
        assert_eq!(seq.base_over_o_bar_dot_o, par.base_over_o_bar_dot_o);
    }
}
