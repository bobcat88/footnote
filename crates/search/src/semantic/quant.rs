//! Int8 vector codec: quantization, stored-blob validation and the SIMD dot-product kernels.
use super::*;

/// `[scale: f32 LE][384 x i8]`: a quarter of the memory of f32, the same ranking (bench E10).
pub(super) fn quantize(v: &[f64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + v.len());
    quantize_into(v, &mut out);
    out
}
/// [`quantize`], appended to `out`: a batch of vectors shares one buffer.
pub(super) fn quantize_into(v: &[f64], out: &mut Vec<u8>) {
    let max = v.iter().fold(0f64, |m, x| m.max(x.abs()));
    let scale = if max > 0.0 { max / 127.0 } else { 1.0 };
    out.extend_from_slice(&(scale as f32).to_le_bytes());
    out.extend(
        v.iter()
            .map(|x| (x / scale).round().clamp(-127.0, 127.0) as i8 as u8),
    );
}
/// Reinterpret the quantized `i8` components (`blob[4..]`) without copying (#207).
#[inline]
pub(super) fn blob_i8(blob: &[u8]) -> &[i8] {
    let bytes = &blob[4..];
    // SAFETY: `i8` and `u8` have size 1 and alignment 1; `bytes` is valid for `bytes.len()` reads.
    unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<i8>(), bytes.len()) }
}

/// The scale of a stored vector, or `Err` when it is not a plausible unit vector (wrong length, non-finite or zero scale, norm far
/// from 1): derived data that was damaged is refused, never ranked.
pub(super) fn check_blob(blob: &[u8]) -> Result<f32> {
    if blob.len() < 5 {
        bail!("corrupt derived vector; rebuild embeddings");
    }
    let scale = f32::from_le_bytes(blob[..4].try_into()?);
    if !scale.is_finite() || scale <= 0.0 {
        bail!("corrupt derived vector; rebuild embeddings");
    }
    let v = blob_i8(blob);
    let sum_sq: i64 = if v.len() <= 65_536 {
        dot_i8(v, v) as i64
    } else {
        v.iter().map(|&x| (x as i64) * (x as i64)).sum()
    };
    let s = scale as f64;
    let norm_sq = (sum_sq as f64) * s * s;
    if !(0.95 * 0.95..=1.05 * 1.05).contains(&norm_sq) {
        bail!("corrupt derived vector; rebuild embeddings");
    }
    Ok(scale)
}
/// [`check_blob`] for a vector that must have `expected_dim` components: the one check of a `[scale: f32 LE][dim x i8]` blob,
/// shared by the stored vectors and the global embedding cache.
pub fn validate_vector_blob(blob: &[u8], expected_dim: usize) -> Result<f32> {
    if expected_dim == 0 || blob.len() != 4 + expected_dim {
        bail!(
            "vector length {} does not match expected dimension {expected_dim}",
            blob.len()
        );
    }
    check_blob(blob)
}
/// Quantize a query vector once to `i8` plus its scale (`max_abs / 127.0`), matching stored row quantization (#672).
pub(super) fn quantize_query(q: &[f64]) -> (Vec<i8>, f32) {
    let max = q.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    if max == 0.0 {
        return (vec![0i8; q.len()], 0.0);
    }
    let inv = 127.0 / max;
    let qi = q
        .iter()
        .map(|x| (x * inv).round().clamp(-127.0, 127.0) as i8)
        .collect();
    (qi, (max / 127.0) as f32)
}

/// Integer dot product over two equal-length `i8` vectors, accumulated in `i32` (#424, #672, #743).
/// Uses the kernel picked once by `dot_kernel`.
#[inline]
pub(super) fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    dot_kernel()(a, b)
}

/// The best dot kernel this CPU can run, detected once per process (#216): AVX-VNNI, then AVX2 on `x86_64`, baseline NEON
/// on `aarch64`, scalar elsewhere. Scans resolve it once and call the pointer for every row.
pub(super) type DotFn = fn(&[i8], &[i8]) -> i32;

pub(super) fn dot_kernel() -> DotFn {
    static KERNEL: std::sync::OnceLock<DotFn> = std::sync::OnceLock::new();
    *KERNEL.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avxvnni") {
                return dot_i8_vnni_checked;
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                return dot_i8_avx2_checked;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            return dot_i8_neon_checked;
        }
        #[cfg(not(target_arch = "aarch64"))]
        dot_i8_scalar
    })
}

/// Safe entry to `dot_i8_avx2`; only handed out by `dot_kernel` (or tests) after AVX2 was detected.
#[cfg(target_arch = "x86_64")]
pub(super) fn dot_i8_avx2_checked(a: &[i8], b: &[i8]) -> i32 {
    assert!(std::arch::is_x86_feature_detected!("avx2"));
    // SAFETY: the assert above guarantees AVX2 is supported.
    unsafe { dot_i8_avx2(a, b) }
}

/// Safe entry to `dot_i8_vnni`; only handed out by `dot_kernel` (or tests) after AVX-VNNI was detected.
#[cfg(target_arch = "x86_64")]
pub(super) fn dot_i8_vnni_checked(a: &[i8], b: &[i8]) -> i32 {
    assert!(std::arch::is_x86_feature_detected!("avxvnni"));
    // SAFETY: the assert above guarantees AVX-VNNI (and AVX2) is supported.
    unsafe { dot_i8_vnni(a, b) }
}

/// Safe entry to `dot_i8_neon`.
#[cfg(target_arch = "aarch64")]
pub(super) fn dot_i8_neon_checked(a: &[i8], b: &[i8]) -> i32 {
    // SAFETY: Baseline AArch64 always includes NEON.
    unsafe { dot_i8_neon(a, b) }
}

/// Scalar `i8 x i8 -> i32` dot product baseline (#672).
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline]
pub(super) fn dot_i8_scalar(a: &[i8], b: &[i8]) -> i32 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| (x as i32) * (y as i32))
        .sum()
}

/// AVX2 `i8 x i8 -> i32` dot product (#424).
///
/// Widens 16 `i8` lanes to `i16` (`_mm256_cvtepi8_epi16`) and accumulates pairwise
/// products into `i32` (`_mm256_madd_epi16`), avoiding `i16` overflow when
/// `(-128) * (-128) * 2 = 32,768`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn dot_i8_avx2(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_loadu_si128, _mm_shuffle_epi32,
        _mm_unpackhi_epi64, _mm256_add_epi32, _mm256_castsi256_si128, _mm256_cvtepi8_epi16,
        _mm256_extracti128_si256, _mm256_madd_epi16, _mm256_setzero_si256,
    };

    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut acc0 = _mm256_setzero_si256();
    let mut acc1 = _mm256_setzero_si256();
    let mut i = 0usize;

    while i + 32 <= len {
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let va0 = unsafe { _mm_loadu_si128(a_ptr.add(i) as *const __m128i) };
        let vb0 = unsafe { _mm_loadu_si128(b_ptr.add(i) as *const __m128i) };
        let va1 = unsafe { _mm_loadu_si128(a_ptr.add(i + 16) as *const __m128i) };
        let vb1 = unsafe { _mm_loadu_si128(b_ptr.add(i + 16) as *const __m128i) };

        let p0 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(va0), _mm256_cvtepi8_epi16(vb0));
        let p1 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(va1), _mm256_cvtepi8_epi16(vb1));
        acc0 = _mm256_add_epi32(acc0, p0);
        acc1 = _mm256_add_epi32(acc1, p1);
        i += 32;
    }

    let mut acc = _mm256_add_epi32(acc0, acc1);
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len <= a.len().min(b.len())` ensures 16 bytes are in-bounds.
        let va = unsafe { _mm_loadu_si128(a_ptr.add(i) as *const __m128i) };
        let vb = unsafe { _mm_loadu_si128(b_ptr.add(i) as *const __m128i) };
        let p = _mm256_madd_epi16(_mm256_cvtepi8_epi16(va), _mm256_cvtepi8_epi16(vb));
        acc = _mm256_add_epi32(acc, p);
        i += 16;
    }

    let hi = _mm256_extracti128_si256::<1>(acc);
    let lo = _mm256_castsi256_si128(acc);
    let sum128 = _mm_add_epi32(lo, hi);
    let hi64 = _mm_unpackhi_epi64(sum128, sum128);
    let sum64 = _mm_add_epi32(sum128, hi64);
    let hi32 = _mm_shuffle_epi32::<0x01>(sum64);
    let sum32 = _mm_add_epi32(sum64, hi32);
    let mut total = _mm_cvtsi128_si32(sum32);

    while i < len {
        // SAFETY: `i < len <= a.len().min(b.len())`.
        total += unsafe { (*a_ptr.add(i) as i32) * (*b_ptr.add(i) as i32) };
        i += 1;
    }
    total
}

/// AVX-VNNI `i8 x i8 -> i32` dot product (#216).
///
/// `vpdpbusd` multiplies unsigned by signed bytes, so `a` is biased with `^ 0x80` (`a + 128` as `u8`):
/// `sum((a + 128) * b) = sum(a * b) + 128 * sum(b)`. Per-vector `sum(b)` comes from a second `vpdpbusd`
/// against ones, and the bias is subtracted at the end. All lanes are exact `i32` (wrapping like the scalar sum).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,avxvnni")]
pub(super) unsafe fn dot_i8_vnni(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::x86_64::{
        __m256i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm_unpackhi_epi64,
        _mm256_add_epi32, _mm256_castsi256_si128, _mm256_dpbusd_avx_epi32,
        _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_set1_epi8, _mm256_setzero_si256,
        _mm256_slli_epi32, _mm256_sub_epi32, _mm256_xor_si256,
    };

    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let bias = _mm256_set1_epi8(i8::MIN);
    let ones = _mm256_set1_epi8(1);
    let mut dot0 = _mm256_setzero_si256();
    let mut dot1 = _mm256_setzero_si256();
    let mut sum0 = _mm256_setzero_si256();
    let mut sum1 = _mm256_setzero_si256();
    let mut i = 0usize;

    while i + 64 <= len {
        // SAFETY: `i + 64 <= len <= a.len().min(b.len())` ensures 64 bytes are in-bounds.
        let va0 = unsafe { _mm256_loadu_si256(a_ptr.add(i) as *const __m256i) };
        let vb0 = unsafe { _mm256_loadu_si256(b_ptr.add(i) as *const __m256i) };
        let va1 = unsafe { _mm256_loadu_si256(a_ptr.add(i + 32) as *const __m256i) };
        let vb1 = unsafe { _mm256_loadu_si256(b_ptr.add(i + 32) as *const __m256i) };
        dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va0, bias), vb0);
        sum0 = _mm256_dpbusd_avx_epi32(sum0, ones, vb0);
        dot1 = _mm256_dpbusd_avx_epi32(dot1, _mm256_xor_si256(va1, bias), vb1);
        sum1 = _mm256_dpbusd_avx_epi32(sum1, ones, vb1);
        i += 64;
    }
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let va = unsafe { _mm256_loadu_si256(a_ptr.add(i) as *const __m256i) };
        let vb = unsafe { _mm256_loadu_si256(b_ptr.add(i) as *const __m256i) };
        dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va, bias), vb);
        sum0 = _mm256_dpbusd_avx_epi32(sum0, ones, vb);
        i += 32;
    }

    // `sum(a*b) = dot - 128 * sum(b)`, lane-wise, then a horizontal add.
    let dot = _mm256_add_epi32(dot0, dot1);
    let sum = _mm256_add_epi32(sum0, sum1);
    let acc = _mm256_sub_epi32(dot, _mm256_slli_epi32::<7>(sum));
    let sum128 = _mm_add_epi32(
        _mm256_castsi256_si128(acc),
        _mm256_extracti128_si256::<1>(acc),
    );
    let sum64 = _mm_add_epi32(sum128, _mm_unpackhi_epi64(sum128, sum128));
    let sum32 = _mm_add_epi32(sum64, _mm_shuffle_epi32::<0x01>(sum64));
    let mut total = _mm_cvtsi128_si32(sum32);

    while i < len {
        // SAFETY: `i < len <= a.len().min(b.len())`.
        total += unsafe { (*a_ptr.add(i) as i32) * (*b_ptr.add(i) as i32) };
        i += 1;
    }
    total
}

/// AArch64 NEON `i8 x i8 -> i32` dot product (#743).
///
/// Uses baseline ARMv8-A NEON without requiring optional `dotprod`: `vmull_s8` produces exact
/// `i16` products (`(-128) * (-128) = 16,384 <= i16::MAX`), and `vpadalq_s16` pairwise-widens
/// `i16 -> i32` and accumulates into 32-bit lanes, avoiding `i16` overflow when
/// `(-128) * (-128) * 2 = 32,768`.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
pub(super) unsafe fn dot_i8_neon(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::aarch64::*;

    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut acc0 = vdupq_n_s32(0);
    let mut acc1 = vdupq_n_s32(0);
    let mut i = 0usize;

    while i + 32 <= len {
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let va0 = unsafe { vld1q_s8(a_ptr.add(i)) };
        let vb0 = unsafe { vld1q_s8(b_ptr.add(i)) };
        let va1 = unsafe { vld1q_s8(a_ptr.add(i + 16)) };
        let vb1 = unsafe { vld1q_s8(b_ptr.add(i + 16)) };

        let p0_lo = vmull_s8(vget_low_s8(va0), vget_low_s8(vb0));
        let p0_hi = vmull_s8(vget_high_s8(va0), vget_high_s8(vb0));
        acc0 = vpadalq_s16(acc0, p0_lo);
        acc0 = vpadalq_s16(acc0, p0_hi);

        let p1_lo = vmull_s8(vget_low_s8(va1), vget_low_s8(vb1));
        let p1_hi = vmull_s8(vget_high_s8(va1), vget_high_s8(vb1));
        acc1 = vpadalq_s16(acc1, p1_lo);
        acc1 = vpadalq_s16(acc1, p1_hi);
        i += 32;
    }

    let mut acc = vaddq_s32(acc0, acc1);
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len <= a.len().min(b.len())` ensures 16 bytes are in-bounds.
        let va = unsafe { vld1q_s8(a_ptr.add(i)) };
        let vb = unsafe { vld1q_s8(b_ptr.add(i)) };
        let p_lo = vmull_s8(vget_low_s8(va), vget_low_s8(vb));
        let p_hi = vmull_s8(vget_high_s8(va), vget_high_s8(vb));
        acc = vpadalq_s16(acc, p_lo);
        acc = vpadalq_s16(acc, p_hi);
        i += 16;
    }

    let mut total = vaddvq_s32(acc);
    while i < len {
        // SAFETY: `i < len <= a.len().min(b.len())`.
        total += unsafe { (*a_ptr.add(i) as i32) * (*b_ptr.add(i) as i32) };
        i += 1;
    }
    total
}

/// Cosine of a stored vector with a unit query vector (see `check_blob` for what is refused).
#[cfg(test)]
pub(super) fn dot_q(blob: &[u8], q: &[f64]) -> Result<f64> {
    let scale = check_blob(blob)? as f64;
    if blob.len() != 4 + q.len() {
        bail!("query vector has the wrong dimension");
    }
    Ok(blob[4..]
        .iter()
        .zip(q)
        .map(|(b, x)| (*b as i8) as f64 * x)
        .sum::<f64>()
        * scale)
}
