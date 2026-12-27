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

    pub(crate) fn estimate_bytes(&self) -> usize {
        self.signs1
            .capacity()
            .saturating_add(self.signs2.capacity())
            .saturating_mul(std::mem::size_of::<f64>())
    }

    /// Apply the orthogonal rotation `H_N D_2 H_N D_1` to `v`, writing into `buf` (length `padded_dim`).
    pub(crate) fn rotate_into(&self, v: &[f32], buf: &mut [f64]) {
        self.rotate_values(v.iter().copied().map(f64::from), buf);
    }

    fn rotate_values(&self, v: impl ExactSizeIterator<Item = f64>, buf: &mut [f64]) {
        debug_assert_eq!(v.len(), self.dim);
        debug_assert_eq!(buf.len(), self.padded_dim);
        for (dst, (src, &s)) in buf.iter_mut().zip(v.zip(&self.signs1)) {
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
    pub(crate) fn rotate(&self, v: &[f32]) -> Vec<f64> {
        let mut buf = vec![0.0; self.padded_dim];
        self.rotate_into(v, &mut buf);
        buf
    }
}

/// In-place normalized Fast Walsh-Hadamard Transform (`O(N log N)`, zero unsafe, zero indexing).
/// Unrolls the `h = 1, 2` butterfly stages into 4-wide register butterflies so LLVM can auto-vectorize cleanly.
fn fwht_normalized(buf: &mut [f64], inv_sqrt_n: f64) {
    let n = buf.len();
    debug_assert!(n.is_power_of_two());
    if n >= 4 {
        for chunk in buf.as_chunks_mut::<4>().0 {
            let x0 = chunk[0];
            let x1 = chunk[1];
            let x2 = chunk[2];
            let x3 = chunk[3];
            let a0 = x0 + x1;
            let a1 = x0 - x1;
            let a2 = x2 + x3;
            let a3 = x2 - x3;
            chunk[0] = a0 + a2;
            chunk[1] = a1 + a3;
            chunk[2] = a0 - a2;
            chunk[3] = a1 - a3;
        }
        let mut h = 4;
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
    } else if n == 2 {
        let u = buf[0];
        let v = buf[1];
        buf[0] = u + v;
        buf[1] = u - v;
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
        let (o_bar_dot_o, _, _) = encode_rotated_into(o, &mut words);
        Self { words, o_bar_dot_o }
    }
}

/// Encode a rotated vector `o` into `words_out` (zero-initialized by caller or overwritten)
/// and return `(<o_bar, o>, 1 / <o_bar, o>, (2 * o_ones - padded_dim) / <o_bar, o>)`.
fn encode_rotated_into(o: &[f64], words_out: &mut [u64]) -> (f32, f32, f32) {
    words_out.fill(0);
    let norm_sq: f64 = o.iter().map(|&x| x * x).sum();
    if !(norm_sq.is_finite() && norm_sq > 0.0) {
        return (0.0, 0.0, 0.0);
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
    let (inv_factor, base_over_factor) = if factor > 0.0 {
        let inv = 1.0 / (factor as f64);
        let inv_f32 = inv as f32;
        if inv_f32.is_finite() && inv_f32 > 0.0 {
            let base_sum = 2 * o_ones - (o.len() as i64);
            (inv_f32, ((base_sum as f64) * inv) as f32)
        } else {
            (0.0, 0.0)
        }
    } else {
        (0.0, 0.0)
    };
    (factor, inv_factor, base_over_factor)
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

/// Pre-quantized query bit-planes for fast POPCNT scoring.
struct QuantizedQuery {
    words_per_row: usize,
    inv_sqrt_n: f64,
    q_min: f64,
    delta: f64,
    planes: Vec<u64>,
    #[cfg_attr(not(test), allow(dead_code))]
    plane_popcnt: [i64; QUERY_BITS],
    q_pop_weighted: i64,
}

impl QuantizedQuery {
    fn from_rotated(q: &[f64]) -> Option<Self> {
        let norm_sq: f64 = q.iter().map(|&x| x * x).sum();
        if !(norm_sq.is_finite() && norm_sq > 0.0) {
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
        let q_pop_weighted: i64 = plane_popcnt
            .iter()
            .enumerate()
            .map(|(b, &pop)| pop << b)
            .sum();

        Some(Self {
            words_per_row,
            inv_sqrt_n,
            q_min,
            delta,
            planes,
            plane_popcnt,
            q_pop_weighted,
        })
    }

    #[inline(always)]
    fn finish_estimate(
        &self,
        weighted_and_ones: i64,
        inv_o_bar_dot_o: f32,
        base_over_o_bar_dot_o: f32,
    ) -> f32 {
        let weighted_sum = (weighted_and_ones << 1) - self.q_pop_weighted;
        let base_term = self.q_min * (base_over_o_bar_dot_o as f64);
        let weighted_term = (self.delta * (weighted_sum as f64)) * (inv_o_bar_dot_o as f64);
        ((base_term + weighted_term) * self.inv_sqrt_n) as f32
    }

    /// Estimate `<o, q'>` using the unbiased RaBitQ inner-product estimator `<o_bar, q'> / <o_bar, o>`,
    /// with `1 / <o_bar, o>` and `(2 * o_ones - padded_dim) / <o_bar, o>` precomputed at index build time.
    #[cfg(test)]
    #[inline]
    fn estimate_ip(
        &self,
        o_words: &[u64],
        inv_o_bar_dot_o: f32,
        base_over_o_bar_dot_o: f32,
    ) -> f32 {
        if inv_o_bar_dot_o <= 0.0 {
            return f32::NEG_INFINITY;
        }
        let weighted_and_ones = weighted_and_ones_scalar(o_words, &self.planes, self.words_per_row);
        self.finish_estimate(weighted_and_ones, inv_o_bar_dot_o, base_over_o_bar_dot_o)
    }
}

/// Number of rows scored per SIMD POPCNT dispatch block (`SCORE_BLOCK * 4 = 1 KiB` on stack).
const SCORE_BLOCK: usize = 256;

/// Runtime-dispatched batch POPCNT block scorer (#962).
type RabitqScoreBlockFn = fn(&QuantizedQuery, &[u64], &[f32], &[f32], &[bool], &mut [f32]);

#[cfg(target_arch = "x86_64")]
#[inline]
fn has_avx512_vpopcntdq() -> bool {
    std::arch::is_x86_feature_detected!("avx512vpopcntdq")
        && std::arch::is_x86_feature_detected!("avx512vl")
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn has_avx2_popcnt() -> bool {
    std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("popcnt")
}

fn rabitq_score_kernel() -> RabitqScoreBlockFn {
    static KERNEL: std::sync::OnceLock<RabitqScoreBlockFn> = std::sync::OnceLock::new();
    *KERNEL.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            if has_avx512_vpopcntdq() {
                return score_block_avx512_dispatch;
            }
            if has_avx2_popcnt() {
                return score_block_avx2_dispatch;
            }
            if std::arch::is_x86_feature_detected!("popcnt") {
                return score_block_popcnt_dispatch;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            return score_block_neon_dispatch;
        }
        #[cfg(not(target_arch = "aarch64"))]
        score_block_scalar
    })
}

#[cfg(test)]
fn rabitq_popcnt_tier_name() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if has_avx512_vpopcntdq() {
            return "avx512vpopcntdq+vl";
        }
        if has_avx2_popcnt() {
            return "avx2+popcnt";
        }
        if std::arch::is_x86_feature_detected!("popcnt") {
            return "popcnt";
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        return "neon";
    }
    #[cfg(not(target_arch = "aarch64"))]
    "scalar"
}

#[inline(always)]
fn weighted_and_ones_fixed<const W: usize>(o: &[u64; W], planes: &[[u64; W]; QUERY_BITS]) -> i64 {
    let mut weighted = 0i64;
    let mut b = 0usize;
    while b < QUERY_BITS {
        let qp = &planes[b];
        let mut ones = 0u32;
        let mut w = 0usize;
        while w < W {
            ones += (o[w] & qp[w]).count_ones();
            w += 1;
        }
        weighted += (ones as i64) << b;
        b += 1;
    }
    weighted
}

#[inline(always)]
fn weighted_and_ones_scalar(o_words: &[u64], planes: &[u64], wpr: usize) -> i64 {
    if wpr == 8 {
        let (o_chunks, _) = o_words.as_chunks::<8>();
        let (p_chunks, _) = planes.as_chunks::<8>();
        if let Some(o) = o_chunks.first()
            && p_chunks.len() >= QUERY_BITS
        {
            let p: [[u64; 8]; QUERY_BITS] = std::array::from_fn(|b| p_chunks[b]);
            return weighted_and_ones_fixed(o, &p);
        }
    }
    if wpr == 16 {
        let (o_chunks, _) = o_words.as_chunks::<16>();
        let (p_chunks, _) = planes.as_chunks::<16>();
        if let Some(o) = o_chunks.first()
            && p_chunks.len() >= QUERY_BITS
        {
            let p: [[u64; 16]; QUERY_BITS] = std::array::from_fn(|b| p_chunks[b]);
            return weighted_and_ones_fixed(o, &p);
        }
    }
    let mut weighted = 0i64;
    for (b, q_plane) in planes.chunks_exact(wpr).take(QUERY_BITS).enumerate() {
        let mut ones = 0i64;
        for (&ow, &qw) in o_words.iter().zip(q_plane.iter()) {
            ones += (ow & qw).count_ones() as i64;
        }
        weighted += ones << b;
    }
    weighted
}

#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
fn score_block_scalar(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    let n = inv_factors
        .len()
        .min(bases.len())
        .min(mask.len())
        .min(scores.len());
    let wpr = qq.words_per_row;
    assert!(n.checked_mul(wpr).is_some_and(|need| words.len() >= need));
    assert!(qq.planes.len() >= QUERY_BITS * wpr);

    if wpr == 8 {
        let (p_chunks, _) = qq.planes.as_chunks::<8>();
        let (w_chunks, _) = words.as_chunks::<8>();
        let planes: [[u64; 8]; QUERY_BITS] = std::array::from_fn(|b| p_chunks[b]);
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            let w_and = weighted_and_ones_fixed(&w_chunks[i], &planes);
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }
    if wpr == 16 {
        let (p_chunks, _) = qq.planes.as_chunks::<16>();
        let (w_chunks, _) = words.as_chunks::<16>();
        let planes: [[u64; 16]; QUERY_BITS] = std::array::from_fn(|b| p_chunks[b]);
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            let w_and = weighted_and_ones_fixed(&w_chunks[i], &planes);
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }
    for i in 0..n {
        if !mask[i] {
            continue;
        }
        let inv = inv_factors[i];
        if inv <= 0.0 {
            scores[i] = f32::NEG_INFINITY;
            continue;
        }
        let o_words = &words[i * wpr..(i + 1) * wpr];
        let w_and = weighted_and_ones_scalar(o_words, &qq.planes, wpr);
        scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
    }
}

#[cfg(target_arch = "x86_64")]
fn score_block_popcnt_dispatch(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    // SAFETY: only handed out after `is_x86_feature_detected!("popcnt")` succeeded.
    unsafe { score_block_popcnt(qq, words, inv_factors, bases, mask, scores) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt")]
unsafe fn score_block_popcnt(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    let n = inv_factors
        .len()
        .min(bases.len())
        .min(mask.len())
        .min(scores.len());
    let wpr = qq.words_per_row;
    assert!(n.checked_mul(wpr).is_some_and(|need| words.len() >= need));
    assert!(qq.planes.len() >= QUERY_BITS * wpr);

    if wpr == 8 {
        let (p_chunks, _) = qq.planes.as_chunks::<8>();
        let (w_chunks, _) = words.as_chunks::<8>();
        let planes: [[u64; 8]; QUERY_BITS] = std::array::from_fn(|b| p_chunks[b]);
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            let w_and = weighted_and_ones_fixed(&w_chunks[i], &planes);
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }
    if wpr == 16 {
        let (p_chunks, _) = qq.planes.as_chunks::<16>();
        let (w_chunks, _) = words.as_chunks::<16>();
        let planes: [[u64; 16]; QUERY_BITS] = std::array::from_fn(|b| p_chunks[b]);
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            let w_and = weighted_and_ones_fixed(&w_chunks[i], &planes);
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }
    for i in 0..n {
        if !mask[i] {
            continue;
        }
        let inv = inv_factors[i];
        if inv <= 0.0 {
            scores[i] = f32::NEG_INFINITY;
            continue;
        }
        let o_words = &words[i * wpr..(i + 1) * wpr];
        let mut weighted = 0i64;
        for (b, q_plane) in qq.planes.chunks_exact(wpr).take(QUERY_BITS).enumerate() {
            let mut ones = 0u64;
            for (&ow, &qw) in o_words.iter().zip(q_plane.iter()) {
                ones += (ow & qw).count_ones() as u64;
            }
            weighted += (ones as i64) << b;
        }
        scores[i] = qq.finish_estimate(weighted, inv, bases[i]);
    }
}

#[cfg(target_arch = "x86_64")]
fn score_block_avx2_dispatch(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    // SAFETY: only handed out after `has_avx2_popcnt()` succeeded.
    unsafe { score_block_avx2(qq, words, inv_factors, bases, mask, scores) }
}

/// AVX2 + POPCNT batch scorer using nibble-LUT `vpshufb` with deferred `vpsadbw` for
/// `words_per_row == 8` and `16`, and hardware `popcnt` for general widths.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,popcnt")]
unsafe fn score_block_avx2(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    use std::arch::x86_64::{
        __m256i, _mm_add_epi64, _mm_cvtsi128_si64, _mm_unpackhi_epi64, _mm256_add_epi8,
        _mm256_add_epi64, _mm256_and_si256, _mm256_castsi256_si128, _mm256_extracti128_si256,
        _mm256_loadu_si256, _mm256_sad_epu8, _mm256_set1_epi8, _mm256_setr_epi8,
        _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_slli_epi64, _mm256_srli_epi16,
    };

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn popcnt_bytes_256(v: __m256i, lut: __m256i, low_mask: __m256i) -> __m256i {
        let lo = _mm256_and_si256(v, low_mask);
        let hi = _mm256_and_si256(_mm256_srli_epi16::<4>(v), low_mask);
        _mm256_add_epi8(_mm256_shuffle_epi8(lut, lo), _mm256_shuffle_epi8(lut, hi))
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn hsum256_i64(v: __m256i) -> i64 {
        let sum128 = _mm_add_epi64(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
        let sum64 = _mm_add_epi64(sum128, _mm_unpackhi_epi64(sum128, sum128));
        _mm_cvtsi128_si64(sum64)
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn plane_cnt_16(
        p_ptr: *const u64,
        b: usize,
        ow: [__m256i; 4],
        lut: __m256i,
        low_mask: __m256i,
    ) -> __m256i {
        // SAFETY: caller guarantees `p_ptr` points to at least `(b + 1) * 16` readable `u64` words.
        let (qp0, qp1, qp2, qp3) = unsafe {
            let qp = p_ptr.add(b * 16);
            (
                _mm256_loadu_si256(qp.cast()),
                _mm256_loadu_si256(qp.add(4).cast()),
                _mm256_loadu_si256(qp.add(8).cast()),
                _mm256_loadu_si256(qp.add(12).cast()),
            )
        };
        // SAFETY: called inside `#[target_feature(enable = "avx2")]`.
        unsafe {
            let a0 = popcnt_bytes_256(_mm256_and_si256(ow[0], qp0), lut, low_mask);
            let a1 = popcnt_bytes_256(_mm256_and_si256(ow[1], qp1), lut, low_mask);
            let a2 = popcnt_bytes_256(_mm256_and_si256(ow[2], qp2), lut, low_mask);
            let a3 = popcnt_bytes_256(_mm256_and_si256(ow[3], qp3), lut, low_mask);
            _mm256_add_epi8(_mm256_add_epi8(a0, a1), _mm256_add_epi8(a2, a3))
        }
    }

    let n = inv_factors
        .len()
        .min(bases.len())
        .min(mask.len())
        .min(scores.len());
    let wpr = qq.words_per_row;
    assert!(n.checked_mul(wpr).is_some_and(|need| words.len() >= need));
    assert!(qq.planes.len() >= QUERY_BITS * wpr);

    if wpr == 8 {
        let lut = _mm256_setr_epi8(
            0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4, 0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2,
            3, 3, 4,
        );
        let low_mask = _mm256_set1_epi8(0x0f);
        let zero = _mm256_setzero_si256();
        let p_ptr = qq.planes.as_ptr();
        let (
            qp0_lo,
            qp0_hi,
            qp1_lo,
            qp1_hi,
            qp2_lo,
            qp2_hi,
            qp3_lo,
            qp3_hi,
            qp4_lo,
            qp4_hi,
            qp5_lo,
            qp5_hi,
        ) = unsafe {
            // SAFETY: `qq.planes.len() >= 6 * 8`, so all 12 256-bit (4-u64) loads are in-bounds.
            (
                _mm256_loadu_si256(p_ptr.cast()),
                _mm256_loadu_si256(p_ptr.add(4).cast()),
                _mm256_loadu_si256(p_ptr.add(8).cast()),
                _mm256_loadu_si256(p_ptr.add(12).cast()),
                _mm256_loadu_si256(p_ptr.add(16).cast()),
                _mm256_loadu_si256(p_ptr.add(20).cast()),
                _mm256_loadu_si256(p_ptr.add(24).cast()),
                _mm256_loadu_si256(p_ptr.add(28).cast()),
                _mm256_loadu_si256(p_ptr.add(32).cast()),
                _mm256_loadu_si256(p_ptr.add(36).cast()),
                _mm256_loadu_si256(p_ptr.add(40).cast()),
                _mm256_loadu_si256(p_ptr.add(44).cast()),
            )
        };
        let w_ptr = words.as_ptr();
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            // SAFETY: `i < n` and `words.len() >= n * 8`, so 8 `u64` words (64 bytes) are in-bounds.
            let (ow_lo, ow_hi) = unsafe {
                let row = w_ptr.add(i * 8);
                (
                    _mm256_loadu_si256(row.cast()),
                    _mm256_loadu_si256(row.add(4).cast()),
                )
            };
            // Each byte of `c_b` is in `0..=16`, so `c0 + 2*c1 + 4*c2 + 8*c3 <= 240 <= 255`
            // and `c4 + 2*c5 <= 48 <= 255` (zero `u8` overflow before `vpsadbw`).
            // SAFETY: called inside `#[target_feature(enable = "avx2,popcnt")]` function.
            let w_and = unsafe {
                let c0 = _mm256_add_epi8(
                    popcnt_bytes_256(_mm256_and_si256(ow_lo, qp0_lo), lut, low_mask),
                    popcnt_bytes_256(_mm256_and_si256(ow_hi, qp0_hi), lut, low_mask),
                );
                let c1 = _mm256_add_epi8(
                    popcnt_bytes_256(_mm256_and_si256(ow_lo, qp1_lo), lut, low_mask),
                    popcnt_bytes_256(_mm256_and_si256(ow_hi, qp1_hi), lut, low_mask),
                );
                let c2 = _mm256_add_epi8(
                    popcnt_bytes_256(_mm256_and_si256(ow_lo, qp2_lo), lut, low_mask),
                    popcnt_bytes_256(_mm256_and_si256(ow_hi, qp2_hi), lut, low_mask),
                );
                let c3 = _mm256_add_epi8(
                    popcnt_bytes_256(_mm256_and_si256(ow_lo, qp3_lo), lut, low_mask),
                    popcnt_bytes_256(_mm256_and_si256(ow_hi, qp3_hi), lut, low_mask),
                );
                let c4 = _mm256_add_epi8(
                    popcnt_bytes_256(_mm256_and_si256(ow_lo, qp4_lo), lut, low_mask),
                    popcnt_bytes_256(_mm256_and_si256(ow_hi, qp4_hi), lut, low_mask),
                );
                let c5 = _mm256_add_epi8(
                    popcnt_bytes_256(_mm256_and_si256(ow_lo, qp5_lo), lut, low_mask),
                    popcnt_bytes_256(_mm256_and_si256(ow_hi, qp5_hi), lut, low_mask),
                );

                // Horner scheme in `u8`: `((((c3 * 2) + c2) * 2 + c1) * 2 + c0)` (max 240).
                let t32 = _mm256_add_epi8(_mm256_add_epi8(c3, c3), c2);
                let t321 = _mm256_add_epi8(_mm256_add_epi8(t32, t32), c1);
                let w0123 = _mm256_add_epi8(_mm256_add_epi8(t321, t321), c0);
                let w45 = _mm256_add_epi8(_mm256_add_epi8(c5, c5), c4);

                let sad0123 = _mm256_sad_epu8(w0123, zero);
                let sad45 = _mm256_slli_epi64::<4>(_mm256_sad_epu8(w45, zero));
                hsum256_i64(_mm256_add_epi64(sad0123, sad45))
            };
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }

    if wpr == 16 {
        let lut = _mm256_setr_epi8(
            0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4, 0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2,
            3, 3, 4,
        );
        let low_mask = _mm256_set1_epi8(0x0f);
        let zero = _mm256_setzero_si256();
        let p_ptr = qq.planes.as_ptr();
        let w_ptr = words.as_ptr();
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            // SAFETY: `i < n` and `words.len() >= n * 16`, so 16 `u64` words (128 bytes) are in-bounds.
            let ow = unsafe {
                let row = w_ptr.add(i * 16);
                [
                    _mm256_loadu_si256(row.cast()),
                    _mm256_loadu_si256(row.add(4).cast()),
                    _mm256_loadu_si256(row.add(8).cast()),
                    _mm256_loadu_si256(row.add(12).cast()),
                ]
            };
            // Each byte of `plane_cnt_16(b)` is in `0..=32`, so `c0 + 2*c1 + 4*c2 <= 224 <= 255`
            // and `c3 + 2*c4 + 4*c5 <= 224 <= 255` (zero `u8` overflow before `vpsadbw`).
            // SAFETY: `qq.planes.len() >= 6 * 16` and called inside `#[target_feature(enable = "avx2,popcnt")]`.
            let w_and = unsafe {
                let c0 = plane_cnt_16(p_ptr, 0, ow, lut, low_mask);
                let c1 = plane_cnt_16(p_ptr, 1, ow, lut, low_mask);
                let c2 = plane_cnt_16(p_ptr, 2, ow, lut, low_mask);
                let c3 = plane_cnt_16(p_ptr, 3, ow, lut, low_mask);
                let c4 = plane_cnt_16(p_ptr, 4, ow, lut, low_mask);
                let c5 = plane_cnt_16(p_ptr, 5, ow, lut, low_mask);

                let t21 = _mm256_add_epi8(_mm256_add_epi8(c2, c2), c1);
                let w012 = _mm256_add_epi8(_mm256_add_epi8(t21, t21), c0);
                let t54 = _mm256_add_epi8(_mm256_add_epi8(c5, c5), c4);
                let w345 = _mm256_add_epi8(_mm256_add_epi8(t54, t54), c3);

                let sad012 = _mm256_sad_epu8(w012, zero);
                let sad345 = _mm256_slli_epi64::<3>(_mm256_sad_epu8(w345, zero));
                hsum256_i64(_mm256_add_epi64(sad012, sad345))
            };
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }

    for i in 0..n {
        if !mask[i] {
            continue;
        }
        let inv = inv_factors[i];
        if inv <= 0.0 {
            scores[i] = f32::NEG_INFINITY;
            continue;
        }
        let o_words = &words[i * wpr..(i + 1) * wpr];
        let mut weighted = 0i64;
        for (b, q_plane) in qq.planes.chunks_exact(wpr).take(QUERY_BITS).enumerate() {
            let mut ones = 0u64;
            for (&ow, &qw) in o_words.iter().zip(q_plane.iter()) {
                ones += (ow & qw).count_ones() as u64;
            }
            weighted += (ones as i64) << b;
        }
        scores[i] = qq.finish_estimate(weighted, inv, bases[i]);
    }
}

#[cfg(target_arch = "x86_64")]
fn score_block_avx512_dispatch(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    // SAFETY: only handed out after `has_avx512_vpopcntdq()` succeeded.
    unsafe { score_block_avx512(qq, words, inv_factors, bases, mask, scores) }
}

/// AVX-512 VPOPCNTDQ + VL batch scorer: pops all 8 `u64` words of a 512-bit row in one instruction per plane.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512vpopcntdq,avx512vl")]
unsafe fn score_block_avx512(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    use std::arch::x86_64::{
        _mm_add_epi64, _mm_cvtsi128_si64, _mm_unpackhi_epi64, _mm256_and_si256,
        _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_popcnt_epi64,
        _mm512_add_epi64, _mm512_and_si512, _mm512_loadu_si512, _mm512_popcnt_epi64,
        _mm512_reduce_add_epi64, _mm512_setzero_si512, _mm512_slli_epi64,
    };

    let n = inv_factors
        .len()
        .min(bases.len())
        .min(mask.len())
        .min(scores.len());
    let wpr = qq.words_per_row;
    assert!(n.checked_mul(wpr).is_some_and(|need| words.len() >= need));
    assert!(qq.planes.len() >= QUERY_BITS * wpr);

    if wpr == 8 {
        let p_ptr = qq.planes.as_ptr();
        // SAFETY: `qq.planes.len() >= 6 * 8`, so all 6 512-bit plane loads are in-bounds.
        let (qp0, qp1, qp2, qp3, qp4, qp5) = unsafe {
            (
                _mm512_loadu_si512(p_ptr.cast()),
                _mm512_loadu_si512(p_ptr.add(8).cast()),
                _mm512_loadu_si512(p_ptr.add(16).cast()),
                _mm512_loadu_si512(p_ptr.add(24).cast()),
                _mm512_loadu_si512(p_ptr.add(32).cast()),
                _mm512_loadu_si512(p_ptr.add(40).cast()),
            )
        };
        let w_ptr = words.as_ptr();
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            // SAFETY: `i < n` and `words.len() >= n * 8`, so 8 `u64` words (64 bytes) are in-bounds.
            let ow = unsafe { _mm512_loadu_si512(w_ptr.add(i * 8).cast()) };
            let p0 = _mm512_popcnt_epi64(_mm512_and_si512(ow, qp0));
            let p1 = _mm512_slli_epi64::<1>(_mm512_popcnt_epi64(_mm512_and_si512(ow, qp1)));
            let p2 = _mm512_slli_epi64::<2>(_mm512_popcnt_epi64(_mm512_and_si512(ow, qp2)));
            let p3 = _mm512_slli_epi64::<3>(_mm512_popcnt_epi64(_mm512_and_si512(ow, qp3)));
            let p4 = _mm512_slli_epi64::<4>(_mm512_popcnt_epi64(_mm512_and_si512(ow, qp4)));
            let p5 = _mm512_slli_epi64::<5>(_mm512_popcnt_epi64(_mm512_and_si512(ow, qp5)));
            let sum_vec = _mm512_add_epi64(
                _mm512_add_epi64(_mm512_add_epi64(p0, p1), _mm512_add_epi64(p2, p3)),
                _mm512_add_epi64(p4, p5),
            );
            let w_and = _mm512_reduce_add_epi64(sum_vec);
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }

    if wpr == 16 {
        let p_ptr = qq.planes.as_ptr();
        let (
            qp0_lo,
            qp0_hi,
            qp1_lo,
            qp1_hi,
            qp2_lo,
            qp2_hi,
            qp3_lo,
            qp3_hi,
            qp4_lo,
            qp4_hi,
            qp5_lo,
            qp5_hi,
        ) = unsafe {
            // SAFETY: `qq.planes.len() >= 6 * 16`, so all 12 512-bit plane loads are in-bounds.
            (
                _mm512_loadu_si512(p_ptr.cast()),
                _mm512_loadu_si512(p_ptr.add(8).cast()),
                _mm512_loadu_si512(p_ptr.add(16).cast()),
                _mm512_loadu_si512(p_ptr.add(24).cast()),
                _mm512_loadu_si512(p_ptr.add(32).cast()),
                _mm512_loadu_si512(p_ptr.add(40).cast()),
                _mm512_loadu_si512(p_ptr.add(48).cast()),
                _mm512_loadu_si512(p_ptr.add(56).cast()),
                _mm512_loadu_si512(p_ptr.add(64).cast()),
                _mm512_loadu_si512(p_ptr.add(72).cast()),
                _mm512_loadu_si512(p_ptr.add(80).cast()),
                _mm512_loadu_si512(p_ptr.add(88).cast()),
            )
        };
        let w_ptr = words.as_ptr();
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            // SAFETY: `i < n` and `words.len() >= n * 16`, so 16 `u64` words (128 bytes) are in-bounds.
            let (ow_lo, ow_hi) = unsafe {
                let row = w_ptr.add(i * 16);
                (
                    _mm512_loadu_si512(row.cast()),
                    _mm512_loadu_si512(row.add(8).cast()),
                )
            };
            let p0 = _mm512_add_epi64(
                _mm512_popcnt_epi64(_mm512_and_si512(ow_lo, qp0_lo)),
                _mm512_popcnt_epi64(_mm512_and_si512(ow_hi, qp0_hi)),
            );
            let p1 = _mm512_slli_epi64::<1>(_mm512_add_epi64(
                _mm512_popcnt_epi64(_mm512_and_si512(ow_lo, qp1_lo)),
                _mm512_popcnt_epi64(_mm512_and_si512(ow_hi, qp1_hi)),
            ));
            let p2 = _mm512_slli_epi64::<2>(_mm512_add_epi64(
                _mm512_popcnt_epi64(_mm512_and_si512(ow_lo, qp2_lo)),
                _mm512_popcnt_epi64(_mm512_and_si512(ow_hi, qp2_hi)),
            ));
            let p3 = _mm512_slli_epi64::<3>(_mm512_add_epi64(
                _mm512_popcnt_epi64(_mm512_and_si512(ow_lo, qp3_lo)),
                _mm512_popcnt_epi64(_mm512_and_si512(ow_hi, qp3_hi)),
            ));
            let p4 = _mm512_slli_epi64::<4>(_mm512_add_epi64(
                _mm512_popcnt_epi64(_mm512_and_si512(ow_lo, qp4_lo)),
                _mm512_popcnt_epi64(_mm512_and_si512(ow_hi, qp4_hi)),
            ));
            let p5 = _mm512_slli_epi64::<5>(_mm512_add_epi64(
                _mm512_popcnt_epi64(_mm512_and_si512(ow_lo, qp5_lo)),
                _mm512_popcnt_epi64(_mm512_and_si512(ow_hi, qp5_hi)),
            ));
            let sum_vec = _mm512_add_epi64(
                _mm512_add_epi64(_mm512_add_epi64(p0, p1), _mm512_add_epi64(p2, p3)),
                _mm512_add_epi64(p4, p5),
            );
            let w_and = _mm512_reduce_add_epi64(sum_vec);
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }

    let w_ptr = words.as_ptr();
    let p_ptr = qq.planes.as_ptr();
    for i in 0..n {
        if !mask[i] {
            continue;
        }
        let inv = inv_factors[i];
        if inv <= 0.0 {
            scores[i] = f32::NEG_INFINITY;
            continue;
        }
        // SAFETY: `i < n` and `words.len() >= n * wpr`.
        let row = unsafe { w_ptr.add(i * wpr) };
        let mut weighted = 0i64;
        for b in 0..QUERY_BITS {
            // SAFETY: `b < QUERY_BITS` and `qq.planes.len() >= QUERY_BITS * wpr`.
            let qp = unsafe { p_ptr.add(b * wpr) };
            let mut acc512 = _mm512_setzero_si512();
            let mut k = 0usize;
            while k + 8 <= wpr {
                // SAFETY: `k + 8 <= wpr` ensures 8 `u64` words are in-bounds for both `row` and `qp`.
                let (ow, qw) = unsafe {
                    (
                        _mm512_loadu_si512(row.add(k).cast()),
                        _mm512_loadu_si512(qp.add(k).cast()),
                    )
                };
                acc512 = _mm512_add_epi64(acc512, _mm512_popcnt_epi64(_mm512_and_si512(ow, qw)));
                k += 8;
            }
            let mut ones = _mm512_reduce_add_epi64(acc512);
            if k + 4 <= wpr {
                // SAFETY: `k + 4 <= wpr` ensures 4 `u64` words are in-bounds for both `row` and `qp`.
                let (ow, qw) = unsafe {
                    (
                        _mm256_loadu_si256(row.add(k).cast()),
                        _mm256_loadu_si256(qp.add(k).cast()),
                    )
                };
                let pop256 = _mm256_popcnt_epi64(_mm256_and_si256(ow, qw));
                let s128 = _mm_add_epi64(
                    _mm256_castsi256_si128(pop256),
                    _mm256_extracti128_si256::<1>(pop256),
                );
                let s64 = _mm_add_epi64(s128, _mm_unpackhi_epi64(s128, s128));
                ones += _mm_cvtsi128_si64(s64);
                k += 4;
            }
            while k < wpr {
                // SAFETY: `k < wpr`.
                ones += unsafe { (*row.add(k) & *qp.add(k)).count_ones() as i64 };
                k += 1;
            }
            weighted += ones << b;
        }
        scores[i] = qq.finish_estimate(weighted, inv, bases[i]);
    }
}

#[cfg(target_arch = "aarch64")]
fn score_block_neon_dispatch(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    // SAFETY: baseline AArch64 always includes NEON.
    unsafe { score_block_neon(qq, words, inv_factors, bases, mask, scores) }
}

/// AArch64 NEON batch scorer using `vcntq_u8` + `vaddlvq_u8` with specialized `wpr == 8` and `16` loops.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn score_block_neon(
    qq: &QuantizedQuery,
    words: &[u64],
    inv_factors: &[f32],
    bases: &[f32],
    mask: &[bool],
    scores: &mut [f32],
) {
    use std::arch::aarch64::*;

    let n = inv_factors
        .len()
        .min(bases.len())
        .min(mask.len())
        .min(scores.len());
    let wpr = qq.words_per_row;
    assert!(n.checked_mul(wpr).is_some_and(|need| words.len() >= need));
    assert!(qq.planes.len() >= QUERY_BITS * wpr);

    let w_bytes = words.as_ptr().cast::<u8>();
    let p_bytes = qq.planes.as_ptr().cast::<u8>();

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn plane_cnt_neon_8(
        p_bytes: *const u8,
        b: usize,
        ow0: uint8x16_t,
        ow1: uint8x16_t,
        ow2: uint8x16_t,
        ow3: uint8x16_t,
    ) -> uint8x16_t {
        // SAFETY: caller guarantees `p_bytes` has at least `(b + 1) * 64` readable bytes.
        let (qp0, qp1, qp2, qp3) = unsafe {
            let qp = p_bytes.add(b * 64);
            (
                vld1q_u8(qp),
                vld1q_u8(qp.add(16)),
                vld1q_u8(qp.add(32)),
                vld1q_u8(qp.add(48)),
            )
        };
        let a0 = vcntq_u8(vandq_u8(ow0, qp0));
        let a1 = vcntq_u8(vandq_u8(ow1, qp1));
        let a2 = vcntq_u8(vandq_u8(ow2, qp2));
        let a3 = vcntq_u8(vandq_u8(ow3, qp3));
        vaddq_u8(vaddq_u8(a0, a1), vaddq_u8(a2, a3))
    }

    if wpr == 8 {
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            // SAFETY: `i < n` and `words.len() >= n * 8` (64 bytes per row).
            let (ow0, ow1, ow2, ow3) = unsafe {
                let row = w_bytes.add(i * 64);
                (
                    vld1q_u8(row),
                    vld1q_u8(row.add(16)),
                    vld1q_u8(row.add(32)),
                    vld1q_u8(row.add(48)),
                )
            };
            // Each byte of `c_b` is in `0..=32`, so `c0 + 2*c1 + 4*c2 <= 224 <= 255`.
            // SAFETY: `qq.planes.len() >= 6 * 8` (64 bytes per plane) and inside NEON function.
            let (c0, c1, c2, c3, c4, c5) = unsafe {
                (
                    plane_cnt_neon_8(p_bytes, 0, ow0, ow1, ow2, ow3),
                    plane_cnt_neon_8(p_bytes, 1, ow0, ow1, ow2, ow3),
                    plane_cnt_neon_8(p_bytes, 2, ow0, ow1, ow2, ow3),
                    plane_cnt_neon_8(p_bytes, 3, ow0, ow1, ow2, ow3),
                    plane_cnt_neon_8(p_bytes, 4, ow0, ow1, ow2, ow3),
                    plane_cnt_neon_8(p_bytes, 5, ow0, ow1, ow2, ow3),
                )
            };

            let t21 = vaddq_u8(vaddq_u8(c2, c2), c1);
            let w012 = vaddq_u8(vaddq_u8(t21, t21), c0);
            let t54 = vaddq_u8(vaddq_u8(c5, c5), c4);
            let w345 = vaddq_u8(vaddq_u8(t54, t54), c3);

            let w_and = (vaddlvq_u8(w012) as i64) + ((vaddlvq_u8(w345) as i64) << 3);
            scores[i] = qq.finish_estimate(w_and, inv, bases[i]);
        }
        return;
    }

    if wpr == 16 {
        for i in 0..n {
            if !mask[i] {
                continue;
            }
            let inv = inv_factors[i];
            if inv <= 0.0 {
                scores[i] = f32::NEG_INFINITY;
                continue;
            }
            // SAFETY: `i < n` and `words.len() >= n * 16` (128 bytes per row).
            let row = unsafe { w_bytes.add(i * 128) };
            let mut weighted = 0i64;
            for b in 0..QUERY_BITS {
                // SAFETY: `b < QUERY_BITS` and `qq.planes.len() >= 6 * 16` (128 bytes per plane).
                let qp = unsafe { p_bytes.add(b * 128) };
                let mut sum_lo = vdupq_n_u8(0);
                let mut sum_hi = vdupq_n_u8(0);
                let mut k = 0usize;
                while k < 64 {
                    // SAFETY: `k + 16 <= 64` and `k + 80 <= 128`.
                    unsafe {
                        sum_lo = vaddq_u8(
                            sum_lo,
                            vcntq_u8(vandq_u8(vld1q_u8(row.add(k)), vld1q_u8(qp.add(k)))),
                        );
                        sum_hi = vaddq_u8(
                            sum_hi,
                            vcntq_u8(vandq_u8(
                                vld1q_u8(row.add(k + 64)),
                                vld1q_u8(qp.add(k + 64)),
                            )),
                        );
                    }
                    k += 16;
                }
                let ones = (vaddlvq_u8(vaddq_u8(sum_lo, sum_hi)) as i64);
                weighted += ones << b;
            }
            scores[i] = qq.finish_estimate(weighted, inv, bases[i]);
        }
        return;
    }

    let w_ptr = words.as_ptr();
    let p_ptr = qq.planes.as_ptr();
    for i in 0..n {
        if !mask[i] {
            continue;
        }
        let inv = inv_factors[i];
        if inv <= 0.0 {
            scores[i] = f32::NEG_INFINITY;
            continue;
        }
        // SAFETY: `i < n` and `words.len() >= n * wpr`.
        let row = unsafe { w_ptr.add(i * wpr) };
        let mut weighted = 0i64;
        for b in 0..QUERY_BITS {
            // SAFETY: `b < QUERY_BITS` and `qq.planes.len() >= QUERY_BITS * wpr`.
            let qp = unsafe { p_ptr.add(b * wpr) };
            let mut ones = 0i64;
            let mut k = 0usize;
            while k + 2 <= wpr {
                // SAFETY: `k + 2 <= wpr` ensures 16 bytes are in-bounds for both `row` and `qp`.
                let cnt = unsafe {
                    vcntq_u8(vandq_u8(
                        vld1q_u8(row.add(k).cast::<u8>()),
                        vld1q_u8(qp.add(k).cast::<u8>()),
                    ))
                };
                ones += vaddlvq_u8(cnt) as i64;
                k += 2;
            }
            while k < wpr {
                // SAFETY: `k < wpr`.
                ones += unsafe { (*row.add(k) & *qp.add(k)).count_ones() as i64 };
                k += 1;
            }
            weighted += ones << b;
        }
        scores[i] = qq.finish_estimate(weighted, inv, bases[i]);
    }
}

/// Compact resident 1-bit RaBitQ index for prefiltering corpora above `SCAN_LIMIT`.
pub(crate) struct RabitqIndex {
    dim: usize,
    words_per_row: usize,
    keys: Vec<(u8, i64)>,
    words: Vec<u64>,
    inv_o_bar_dot_o: Vec<f32>,
    base_over_o_bar_dot_o: Vec<f32>,
    rotator: RabitqRotator,
}

impl RabitqIndex {
    /// Build a `RabitqIndex` from `(key, unit_vector)` pairs.
    #[cfg(test)]
    pub(crate) fn build_from_vectors(dim: usize, rows: &[((u8, i64), Vec<f32>)]) -> Result<Self> {
        if dim == 0 {
            bail!("rabitq dimension must be positive");
        }
        let rotator = RabitqRotator::new(dim);
        let words_per_row = rotator.words_per_row();
        let mut keys = Vec::with_capacity(rows.len());
        let mut words = vec![0u64; rows.len() * words_per_row];
        let mut inv_o_bar_dot_o = Vec::with_capacity(rows.len());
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
            let (_, inv_factor, base_over_factor) =
                encode_rotated_into(&rot_buf, &mut words[start..start + words_per_row]);
            keys.push(*key);
            inv_o_bar_dot_o.push(inv_factor);
            base_over_o_bar_dot_o.push(base_over_factor);
        }

        Ok(Self {
            dim,
            words_per_row,
            keys,
            words,
            inv_o_bar_dot_o,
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
        let has_corpus_tables = crate::store::table_exists(c, "chunks")?
            && crate::store::table_exists(c, "sources")?
            && crate::store::table_exists(c, "records")?;
        let sql = if has_corpus_tables {
            "SELECT e.kind,e.id,e.vector FROM embeddings e WHERE e.model=?1 AND ((e.kind='chunk' AND EXISTS(SELECT 1 FROM chunks c JOIN sources s ON s.id=c.source_id WHERE c.id=e.id AND s.status='indexed')) OR (e.kind='record' AND EXISTS(SELECT 1 FROM records r WHERE r.id=e.id))) ORDER BY e.kind,e.id"
        } else {
            "SELECT kind,id,vector FROM embeddings WHERE model=?1 ORDER BY kind,id"
        };
        let mut stmt = c.prepare(sql)?;
        let mut rows = stmt.query([identity])?;
        let mut keys = Vec::new();
        let mut words = Vec::new();
        let mut inv_o_bar_dot_o = Vec::new();
        let mut base_over_o_bar_dot_o = Vec::new();
        let mut rotator: Option<RabitqRotator> = None;
        let mut batch_keys: Vec<(u8, i64)> = Vec::new();
        let mut batch_blobs: Vec<u8> = Vec::new();
        let mut blob_len: usize = 0;

        let encode_batch = |b_keys: &[(u8, i64)],
                            b_blobs: &[u8],
                            row_blob_len: usize,
                            rot: &RabitqRotator,
                            keys: &mut Vec<(u8, i64)>,
                            words: &mut Vec<u64>,
                            inv_o_bar_dot_o: &mut Vec<f32>,
                            base_over_o_bar_dot_o: &mut Vec<f32>|
         -> Result<()> {
            let batch_len = b_keys.len();
            if batch_len == 0 {
                return Ok(());
            }
            let wpr = rot.words_per_row();
            let base_row = keys.len();
            keys.extend_from_slice(b_keys);
            let words_start = words.len();
            words.resize(words_start + batch_len * wpr, 0);
            inv_o_bar_dot_o.resize(base_row + batch_len, 0.0);
            base_over_o_bar_dot_o.resize(base_row + batch_len, 0.0);

            let words_slice = &mut words[words_start..];
            let inv_slice = &mut inv_o_bar_dot_o[base_row..];
            let bases_slice = &mut base_over_o_bar_dot_o[base_row..];

            let requested_threads = if batch_len >= parallel_threshold && max_threads > 1 {
                std::thread::available_parallelism()
                    .map_or(1, |p| p.get())
                    .min(max_threads)
                    .min(batch_len)
            } else {
                1
            };
            let helpers = super::HelperSlots::acquire(requested_threads.saturating_sub(1));
            let threads = 1 + helpers.count();

            let encode_slice = |blobs_slice: &[u8],
                                w_slice: &mut [u64],
                                inv_out: &mut [f32],
                                bof_slice: &mut [f32]|
             -> Result<()> {
                let mut rot_buf = vec![0.0; rot.padded_dim()];
                for (i, blob) in blobs_slice.chunks_exact(row_blob_len).enumerate() {
                    let scale = check_blob(blob)? as f64;
                    let raw = blob_i8(blob);
                    if raw.len() != rot.dim() {
                        bail!("corrupt derived vector; rebuild embeddings");
                    }
                    rot.rotate_values(raw.iter().map(|&x| f64::from(x) * scale), &mut rot_buf);
                    let (_, inv_factor, base_over_factor) =
                        encode_rotated_into(&rot_buf, &mut w_slice[i * wpr..(i + 1) * wpr]);
                    inv_out[i] = inv_factor;
                    bof_slice[i] = base_over_factor;
                }
                Ok(())
            };

            if threads > 1 {
                let chunk_size = batch_len.div_ceil(threads);
                std::thread::scope(|s| -> Result<()> {
                    let mut handles = Vec::with_capacity(threads);
                    let mut b_rest = b_blobs;
                    let mut w_rest = words_slice;
                    let mut inv_rest = inv_slice;
                    let mut bof_rest = bases_slice;
                    let mut remaining = batch_len;
                    while remaining > 0 {
                        let take = chunk_size.min(remaining);
                        let (bc, br) = b_rest.split_at(take * row_blob_len);
                        let (wc, wr) = w_rest.split_at_mut(take * wpr);
                        let (invc, invr) = inv_rest.split_at_mut(take);
                        let (bofc, bofr) = bof_rest.split_at_mut(take);
                        b_rest = br;
                        w_rest = wr;
                        inv_rest = invr;
                        bof_rest = bofr;
                        remaining -= take;
                        if remaining == 0 {
                            encode_slice(bc, wc, invc, bofc)?;
                        } else {
                            handles.push(s.spawn(move || encode_slice(bc, wc, invc, bofc)));
                        }
                    }
                    for h in handles {
                        h.join()
                            .map_err(|_| anyhow::anyhow!("rabitq build worker panicked"))??;
                    }
                    Ok(())
                })?;
            } else {
                encode_slice(b_blobs, words_slice, inv_slice, bases_slice)?;
            }
            drop(helpers);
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
                blob_len = blob.len();
                rotator = Some(RabitqRotator::new(raw.len()));
            } else if blob.len() != blob_len {
                bail!("corrupt derived vector; rebuild embeddings");
            }
            batch_keys.push((u8::from(kind == "record"), id));
            batch_blobs.extend_from_slice(blob);
            if batch_keys.len() >= flush_size {
                if let Some(rot) = rotator.as_ref() {
                    encode_batch(
                        &batch_keys,
                        &batch_blobs,
                        blob_len,
                        rot,
                        &mut keys,
                        &mut words,
                        &mut inv_o_bar_dot_o,
                        &mut base_over_o_bar_dot_o,
                    )?;
                }
                batch_keys.clear();
                batch_blobs.clear();
            }
        }
        if !batch_keys.is_empty()
            && let Some(rot) = rotator.as_ref()
        {
            encode_batch(
                &batch_keys,
                &batch_blobs,
                blob_len,
                rot,
                &mut keys,
                &mut words,
                &mut inv_o_bar_dot_o,
                &mut base_over_o_bar_dot_o,
            )?;
        }

        let rot = rotator.unwrap_or_else(|| RabitqRotator::new(1));
        Ok(Self {
            dim: rot.dim(),
            words_per_row: rot.words_per_row(),
            keys,
            words,
            inv_o_bar_dot_o,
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

    /// Bytes occupied by the packed 1-bit codes and precomputed factors (excluding keys).
    #[cfg(test)]
    pub(crate) fn code_bytes(&self) -> usize {
        self.words.len() * std::mem::size_of::<u64>()
            + self.inv_o_bar_dot_o.len() * std::mem::size_of::<f32>()
            + self.base_over_o_bar_dot_o.len() * std::mem::size_of::<f32>()
    }

    /// Conservative estimate of heap memory retained by this index.
    pub(crate) fn estimate_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(u8, i64)>()),
            )
            .saturating_add(
                self.words
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u64>()),
            )
            .saturating_add(
                self.inv_o_bar_dot_o
                    .capacity()
                    .saturating_mul(std::mem::size_of::<f32>()),
            )
            .saturating_add(
                self.base_over_o_bar_dot_o
                    .capacity()
                    .saturating_mul(std::mem::size_of::<f32>()),
            )
            .saturating_add(self.rotator.estimate_bytes())
    }

    /// Whether `other` indexes the same rows in the same order, so one keep mask serves both.
    pub(crate) fn same_rows(&self, other: &Self) -> bool {
        self.keys == other.keys
    }

    /// Fill `mask` with `keep(kind, id)` for every row (`kind`: 0 chunk, 1 record).
    pub(crate) fn keep_mask_into(&self, keep: &impl Fn(u8, i64) -> bool, mask: &mut Vec<bool>) {
        mask.clear();
        mask.extend(self.keys.iter().map(|&(kind, id)| keep(kind, id)));
    }

    /// Score the rows `mask` keeps against `query` using runtime-dispatched POPCNT and return the top `m` keys.
    pub(crate) fn top_m_masked(
        &self,
        query: &[f32],
        m: usize,
        mask: &[bool],
    ) -> Result<Vec<(u8, i64)>> {
        self.top_m_masked_with_kernel(
            query,
            m,
            mask,
            super::PARALLEL_SCAN_THRESHOLD,
            super::PARALLEL_SCAN_MAX_THREADS,
            rabitq_score_kernel(),
        )
    }

    /// The top `m` keys passing `keep`.
    #[cfg(test)]
    pub(crate) fn top_m(
        &self,
        query: &[f32],
        m: usize,
        keep: &impl Fn(u8, i64) -> bool,
    ) -> Result<Vec<(u8, i64)>> {
        self.top_m_with_options(
            query,
            m,
            keep,
            super::PARALLEL_SCAN_THRESHOLD,
            super::PARALLEL_SCAN_MAX_THREADS,
        )
    }

    #[cfg(test)]
    pub(crate) fn top_m_with_options_test(
        &self,
        query: &[f32],
        m: usize,
        mask: &[bool],
        parallel_threshold: usize,
        max_threads: usize,
    ) -> Result<Vec<(u8, i64)>> {
        self.top_m_masked_with_kernel(
            query,
            m,
            mask,
            parallel_threshold,
            max_threads,
            rabitq_score_kernel(),
        )
    }

    #[cfg(test)]
    fn top_m_with_options(
        &self,
        query: &[f32],
        m: usize,
        keep: &impl Fn(u8, i64) -> bool,
        parallel_threshold: usize,
        max_threads: usize,
    ) -> Result<Vec<(u8, i64)>> {
        self.top_m_with_kernel(
            query,
            m,
            keep,
            parallel_threshold,
            max_threads,
            rabitq_score_kernel(),
        )
    }

    #[cfg(test)]
    fn top_m_with_kernel(
        &self,
        query: &[f32],
        m: usize,
        keep: &impl Fn(u8, i64) -> bool,
        parallel_threshold: usize,
        max_threads: usize,
        score_block: RabitqScoreBlockFn,
    ) -> Result<Vec<(u8, i64)>> {
        let mut mask = Vec::new();
        self.keep_mask_into(keep, &mut mask);
        self.top_m_masked_with_kernel(
            query,
            m,
            &mask,
            parallel_threshold,
            max_threads,
            score_block,
        )
    }

    fn top_m_masked_with_kernel(
        &self,
        query: &[f32],
        m: usize,
        keep_mask: &[bool],
        parallel_threshold: usize,
        max_threads: usize,
        score_block: RabitqScoreBlockFn,
    ) -> Result<Vec<(u8, i64)>> {
        if keep_mask.len() != self.keys.len() {
            bail!("keep mask does not cover the RaBitQ index");
        }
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

        let requested_threads = if self.keys.len() >= parallel_threshold && max_threads > 1 {
            std::thread::available_parallelism()
                .map_or(1, |p| p.get())
                .min(max_threads)
                .min(self.keys.len())
        } else {
            1
        };

        let wpr = self.words_per_row;
        let score_masked = |keys: &[(u8, i64)],
                            inv_factors: &[f32],
                            bases: &[f32],
                            words: &[u64],
                            mask: &[bool]|
         -> std::collections::BinaryHeap<Entry> {
            let mut heap = std::collections::BinaryHeap::with_capacity(m.min(keys.len()));
            let mut scores_buf = [0.0f32; SCORE_BLOCK];
            let mut pos = 0usize;
            while pos < keys.len() {
                let take = SCORE_BLOCK.min(keys.len() - pos);
                let m_slice = &mask[pos..pos + take];
                if !m_slice.contains(&true) {
                    pos += take;
                    continue;
                }
                score_block(
                    &qq,
                    &words[pos * wpr..(pos + take) * wpr],
                    &inv_factors[pos..pos + take],
                    &bases[pos..pos + take],
                    m_slice,
                    &mut scores_buf[..take],
                );
                for i in 0..take {
                    if !m_slice[i] {
                        continue;
                    }
                    let entry = Entry {
                        key: keys[pos + i],
                        est: scores_buf[i],
                    };
                    if heap.len() < m {
                        heap.push(entry);
                    } else if let Some(mut worst) = heap.peek_mut()
                        && entry < *worst
                    {
                        *worst = entry;
                    }
                }
                pos += take;
            }
            heap
        };
        let helpers = super::HelperSlots::acquire(requested_threads.saturating_sub(1));
        let threads = 1 + helpers.count();
        let heap = if threads > 1 {
            let chunk_size = self.keys.len().div_ceil(threads);
            std::thread::scope(|s| -> Result<std::collections::BinaryHeap<Entry>> {
                let mut handles = Vec::with_capacity(threads);
                let mut k_rest = self.keys.as_slice();
                let mut inv_rest = self.inv_o_bar_dot_o.as_slice();
                let mut b_rest = self.base_over_o_bar_dot_o.as_slice();
                let mut w_rest = self.words.as_slice();
                let mut m_rest = keep_mask;
                let mut local_heap = None;
                while !k_rest.is_empty() {
                    let take = chunk_size.min(k_rest.len());
                    let (kc, kr) = k_rest.split_at(take);
                    let (invc, invr) = inv_rest.split_at(take);
                    let (bc, br) = b_rest.split_at(take);
                    let (wc, wr) = w_rest.split_at(take * wpr);
                    let (mc, mr) = m_rest.split_at(take);
                    k_rest = kr;
                    inv_rest = invr;
                    b_rest = br;
                    w_rest = wr;
                    m_rest = mr;
                    if k_rest.is_empty() {
                        local_heap = Some(score_masked(kc, invc, bc, wc, mc));
                    } else {
                        handles.push(s.spawn(move || score_masked(kc, invc, bc, wc, mc)));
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
            score_masked(
                &self.keys,
                &self.inv_o_bar_dot_o,
                &self.base_over_o_bar_dot_o,
                &self.words,
                keep_mask,
            )
        };
        drop(helpers);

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

    fn unit_vec(seed: u64, dim: usize) -> Vec<f32> {
        let mut rng = SplitMix64(seed);
        let v: Vec<f64> = (0..dim)
            .map(|_| {
                let u = (rng.next_u64() >> 11) as f64 / ((1u64 << 53) as f64);
                u * 2.0 - 1.0
            })
            .collect();
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        v.into_iter().map(|x| (x / norm) as f32).collect()
    }

    fn dot(a: &[impl Into<f64> + Copy], b: &[impl Into<f64> + Copy]) -> f64 {
        a.iter().zip(b).map(|(&x, &y)| x.into() * y.into()).sum()
    }

    #[test]
    fn non_finite_vectors_are_not_quantized() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut v = vec![0.5f64; 128];
            v[7] = bad;
            assert!(QuantizedQuery::from_rotated(&v).is_none(), "{bad}");
            let code = RabitqCode::from_rotated(&v);
            assert_eq!(code.o_bar_dot_o, 0.0, "{bad}");
            assert!(code.words.iter().all(|&w| w == 0), "{bad}");
        }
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
        assert!(
            (norm_a - dot(&a, &a).sqrt()).abs() < 1e-12,
            "norm_a={norm_a}"
        );
        assert!(
            (norm_b - dot(&b, &b).sqrt()).abs() < 1e-12,
            "norm_b={norm_b}"
        );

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
            let mut q: Vec<f32> = target
                .iter()
                .zip(&noise)
                .map(|(&t, &n)| t * 0.85 + n * 0.15)
                .collect();
            let qnorm = dot(&q, &q).sqrt();
            for x in &mut q {
                *x = (f64::from(*x) / qnorm) as f32;
            }

            let q_rot = idx.rotator.rotate(&q);
            let qq = QuantizedQuery::from_rotated(&q_rot).unwrap();
            for (i, (_, v)) in rows.iter().enumerate() {
                let exact = dot(v, &q);
                let start = i * idx.words_per_row;
                let est = qq.estimate_ip(
                    &idx.words[start..start + idx.words_per_row],
                    idx.inv_o_bar_dot_o[i],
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
        let rows: Vec<((u8, i64), Vec<f32>)> = (0..500)
            .map(|i| ((0u8, i + 1), unit_vec(777 + i as u64, 384)))
            .collect();
        let a = RabitqIndex::build_from_vectors(384, &rows).unwrap();
        let b = RabitqIndex::build_from_vectors(384, &rows).unwrap();
        assert_eq!(a.words, b.words);
        assert_eq!(a.inv_o_bar_dot_o, b.inv_o_bar_dot_o);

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
        let rows: Vec<((u8, i64), Vec<f32>)> = (1..=N)
            .map(|i| ((0u8, i as i64), unit_vec(i as u64, D)))
            .collect();
        let idx = RabitqIndex::build_from_vectors(D, &rows).unwrap();
        let q = unit_vec(999, D);
        let q_rot = idx.rotator.rotate(&q);
        let qq = QuantizedQuery::from_rotated(&q_rot).unwrap();

        for i in 0..N {
            let o_words = &idx.words[i * idx.words_per_row..(i + 1) * idx.words_per_row];
            let inv_factor = idx.inv_o_bar_dot_o[i];
            let precomputed = qq.estimate_ip(o_words, inv_factor, idx.base_over_o_bar_dot_o[i]);
            let factor = RabitqCode::from_rotated(&idx.rotator.rotate(&rows[i].1)).o_bar_dot_o;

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
        assert_eq!(seq.inv_o_bar_dot_o, par.inv_o_bar_dot_o);
        assert_eq!(seq.base_over_o_bar_dot_o, par.base_over_o_bar_dot_o);
    }

    /// #962: every active POPCNT scoring tier on the host matches scalar bit-for-bit across
    /// `words_per_row ∈ {1, 2, 8, 16, 32}`, including extreme bit patterns, `inv <= 0.0` guards,
    /// and masked rows.
    #[test]
    fn rabitq_popcnt_tiers_match_scalar_bit_exact() {
        let mut tiers: Vec<(&str, RabitqScoreBlockFn)> = vec![
            ("dispatched", rabitq_score_kernel()),
            ("scalar", score_block_scalar),
        ];
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("popcnt") {
                tiers.push(("popcnt", score_block_popcnt_dispatch));
            }
            if has_avx2_popcnt() {
                tiers.push(("avx2+popcnt", score_block_avx2_dispatch));
            }
            if has_avx512_vpopcntdq() {
                tiers.push(("avx512vpopcntdq+vl", score_block_avx512_dispatch));
            }
        }
        #[cfg(target_arch = "aarch64")]
        tiers.push(("neon", score_block_neon_dispatch));

        for &dim in &[1usize, 64, 128, 384, 512, 768, 1024, 1536] {
            let rot = RabitqRotator::new(dim);
            let wpr = rot.words_per_row();
            let q = unit_vec(4242 + dim as u64, dim);
            let q_rot = rot.rotate(&q);
            let qq = QuantizedQuery::from_rotated(&q_rot).unwrap();

            // Synthetic rows: all-zeros, all-ones, alternating patterns, and seeded random codes.
            let n = 19usize;
            let mut rng = SplitMix64(0x1234_5678_9abc_def0 ^ (dim as u64));
            let mut words = vec![0u64; n * wpr];
            for r in 0..n {
                let row = &mut words[r * wpr..(r + 1) * wpr];
                match r {
                    0 => row.fill(0u64),
                    1 => row.fill(u64::MAX),
                    2 => row.fill(0x5555_5555_5555_5555),
                    3 => row.fill(0xaaaa_aaaa_aaaa_aaaa),
                    _ => {
                        for w in row.iter_mut() {
                            *w = rng.next_u64();
                        }
                    }
                }
            }
            let mut inv_factors: Vec<f32> = (0..n).map(|r| 1.1 + (r as f32) * 0.03).collect();
            inv_factors[4] = 0.0; // zero-factor guard -> NEG_INFINITY
            inv_factors[5] = -0.5; // negative-factor guard -> NEG_INFINITY
            let bases: Vec<f32> = (0..n).map(|r| (r as f32) * 0.5 - 4.0).collect();
            let mask: Vec<bool> = (0..n).map(|r| r % 6 != 3).collect();

            // Also verify direct `and_ones` reconstruction (`q_min = 0, delta = 0.5, inv_sqrt_n = 1, inv = 1`)
            // so `scores[r]` equals exact integer `weighted_and_ones` (bit-exact in `f32` for <= 2^24).
            let raw_qq = QuantizedQuery {
                words_per_row: wpr,
                inv_sqrt_n: 1.0,
                q_min: 0.0,
                delta: 0.5,
                planes: qq.planes.clone(),
                plane_popcnt: [0; QUERY_BITS],
                q_pop_weighted: 0,
            };
            let ones_inv = vec![1.0f32; n];
            let zero_base = vec![0.0f32; n];
            let all_true = vec![true; n];
            let mut expected_and_ones = vec![0.0f32; n];
            score_block_scalar(
                &raw_qq,
                &words,
                &ones_inv,
                &zero_base,
                &all_true,
                &mut expected_and_ones,
            );
            for r in 0..n {
                let want_i64 =
                    weighted_and_ones_scalar(&words[r * wpr..(r + 1) * wpr], &raw_qq.planes, wpr);
                assert_eq!(expected_and_ones[r] as i64, want_i64);
            }

            let mut expected_scores = vec![f32::NAN; n];
            score_block_scalar(
                &qq,
                &words,
                &inv_factors,
                &bases,
                &mask,
                &mut expected_scores,
            );

            for (name, tier) in &tiers {
                let mut got_and_ones = vec![0.0f32; n];
                tier(
                    &raw_qq,
                    &words,
                    &ones_inv,
                    &zero_base,
                    &all_true,
                    &mut got_and_ones,
                );
                for r in 0..n {
                    assert_eq!(
                        got_and_ones[r].to_bits(),
                        expected_and_ones[r].to_bits(),
                        "and_ones mismatch for {name} dim={dim} wpr={wpr} row={r}"
                    );
                }

                let mut got_scores = vec![f32::NAN; n];
                tier(&qq, &words, &inv_factors, &bases, &mask, &mut got_scores);
                for r in 0..n {
                    assert_eq!(
                        got_scores[r].to_bits(),
                        expected_scores[r].to_bits(),
                        "score mismatch for {name} dim={dim} wpr={wpr} row={r}"
                    );
                }
            }
        }
    }

    /// Release-mode microbenchmark for #962: RaBitQ index build and `top_m` POPCNT scan at
    /// `N = 100_000` (`dim = 384` and `768`), comparing scalar vs runtime-dispatched POPCNT.
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_rabitq_popcnt_scan -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_rabitq_popcnt_scan() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_rabitq_popcnt_scan (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        const N: usize = 100_000;
        const M: usize = 400;
        const WARMUP: usize = 2;
        const ROUNDS: usize = 11;
        let tier = rabitq_popcnt_tier_name();

        for &dim in &[384usize, 768usize] {
            let rotator = RabitqRotator::new(dim);
            let wpr = rotator.words_per_row();
            let mut rng = SplitMix64(0x9620_0000_0000_0001 ^ (dim as u64));
            let mut raw_vec = vec![0.0f64; dim];
            let mut rot_buf = vec![0.0f64; rotator.padded_dim()];

            let t_build = std::time::Instant::now();
            let mut keys = Vec::with_capacity(N);
            let mut words = vec![0u64; N * wpr];
            let mut inv_o_bar_dot_o = Vec::with_capacity(N);
            let mut base_over_o_bar_dot_o = Vec::with_capacity(N);
            for i in 0..N {
                let mut norm_sq = 0.0f64;
                for x in &mut raw_vec {
                    let u = ((rng.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)) * 2.0 - 1.0;
                    *x = u;
                    norm_sq += u * u;
                }
                let inv_norm = 1.0 / norm_sq.sqrt();
                for x in &mut raw_vec {
                    *x *= inv_norm;
                }
                rotator.rotate_values(raw_vec.iter().copied(), &mut rot_buf);
                let (_, inv_factor, base_over_factor) =
                    encode_rotated_into(&rot_buf, &mut words[i * wpr..(i + 1) * wpr]);
                keys.push((0u8, i as i64 + 1));
                inv_o_bar_dot_o.push(inv_factor);
                base_over_o_bar_dot_o.push(base_over_factor);
            }
            let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;

            let idx = RabitqIndex {
                dim,
                words_per_row: wpr,
                keys,
                words,
                inv_o_bar_dot_o,
                base_over_o_bar_dot_o,
                rotator,
            };

            let queries: Vec<Vec<f32>> = (0..WARMUP + ROUNDS)
                .map(|qi| unit_vec(0xbeef_0000 + (dim as u64) * 100 + qi as u64, dim))
                .collect();

            // Verify bit-exact top-M parity between scalar and dispatched POPCNT.
            let ref_seq = idx
                .top_m_with_kernel(
                    &queries[0],
                    M,
                    &|_, _| true,
                    super::super::PARALLEL_SCAN_THRESHOLD,
                    super::super::PARALLEL_SCAN_MAX_THREADS,
                    score_block_scalar,
                )
                .unwrap();
            let got_simd = idx.top_m(&queries[0], M, &|_, _| true).unwrap();
            assert_eq!(ref_seq, got_simd, "top_m mismatch at dim={dim}");

            let mut scalar_ms = Vec::with_capacity(ROUNDS);
            let mut simd_ms = Vec::with_capacity(ROUNDS);
            for (r, q) in queries.iter().enumerate() {
                let t0 = std::time::Instant::now();
                let res_s = idx
                    .top_m_with_kernel(
                        q,
                        M,
                        &|_, _| true,
                        super::super::PARALLEL_SCAN_THRESHOLD,
                        super::super::PARALLEL_SCAN_MAX_THREADS,
                        score_block_scalar,
                    )
                    .unwrap();
                std::hint::black_box(&res_s);
                let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                let t1 = std::time::Instant::now();
                let res_d = idx.top_m(q, M, &|_, _| true).unwrap();
                std::hint::black_box(&res_d);
                let dt_d = t1.elapsed().as_secs_f64() * 1000.0;

                assert_eq!(res_s, res_d);
                if r >= WARMUP {
                    scalar_ms.push(dt_s);
                    simd_ms.push(dt_d);
                }
            }

            let median = |v: &mut [f64]| -> f64 {
                v.sort_by(|a, b| a.total_cmp(b));
                v[v.len() / 2]
            };
            let s_med = median(&mut scalar_ms);
            let d_med = median(&mut simd_ms);
            println!(
                "BENCH_RABITQ_DIM_{dim}: n={N} m={M} tier={tier} build_ms={build_ms:.2} scan_scalar_med={s_med:.3} scan_simd_med={d_med:.3} speedup={:.3}x",
                s_med / d_med
            );
        }
    }
}
