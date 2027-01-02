//! Int8 vector codec: quantization, stored-blob validation and the SIMD dot-product kernels.
use anyhow::{Result, bail};

/// `[scale: f32 LE][384 x i8]`: a quarter of the memory of f32, the same ranking (bench E10).
pub(super) fn quantize(v: &[impl Into<f64> + Copy]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + v.len());
    quantize_values(v, &mut out);
    out
}
/// [`quantize`], appended to `out`: a batch of vectors shares one buffer.
pub(super) fn quantize_into(v: &[f32], out: &mut Vec<u8>) {
    quantize_values(v, out);
}

fn quantize_values(v: &[impl Into<f64> + Copy], out: &mut Vec<u8>) {
    let mut max = 0f64;
    let mut has_non_finite = false;
    for &x in v {
        let val = x.into();
        if !val.is_finite() {
            has_non_finite = true;
            break;
        }
        max = max.max(val.abs());
    }
    let scale = (max / 127.0) as f32;
    if has_non_finite || max == 0.0 || !scale.is_finite() || scale <= 0.0 {
        out.extend_from_slice(&1.0_f32.to_le_bytes());
        out.extend(std::iter::repeat_n(0u8, v.len()));
        return;
    }
    let inv_scale = 127.0 / max;
    out.extend_from_slice(&scale.to_le_bytes());
    out.extend(
        v.iter()
            .map(|&x| (x.into() * inv_scale).round().clamp(-127.0, 127.0) as i8 as u8),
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
    let norm_sq = blob_norm_sq(blob, scale);
    if !(0.95 * 0.95..=1.05 * 1.05).contains(&norm_sq) {
        bail!("corrupt derived vector; rebuild embeddings");
    }
    Ok(scale)
}
/// The squared norm [`check_blob`] bounds, for a blob of at least five bytes and its stored scale.
pub(super) fn blob_norm_sq(blob: &[u8], scale: f32) -> f64 {
    let v = blob_i8(blob);
    let sum_sq: i64 = if v.len() <= 65_536 {
        dot_i8(v, v) as i64
    } else {
        v.iter().map(|&x| (x as i64) * (x as i64)).sum()
    };
    let s = scale as f64;
    (sum_sq as f64) * s * s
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
pub(super) fn quantize_query(q: &[f32]) -> (Vec<i8>, f32) {
    quantize_query_values(q)
}

/// The shadow evaluator also accepts caller-supplied f64 vectors.
pub(super) fn quantize_query_values(q: &[impl Into<f64> + Copy]) -> (Vec<i8>, f32) {
    let max = q.iter().fold(0.0f64, |m, &x| m.max(x.into().abs()));
    // `f64::max` skips NaN, so an infinite or too large value is what can leave `max` or the scale non-finite.
    // Subnormal `max` can also underflow `(max / 127.0) as f32` to `0.0` (#1283).
    let scale = (max / 127.0) as f32;
    if max == 0.0 || !scale.is_finite() || scale <= 0.0 {
        return (vec![0i8; q.len()], 0.0);
    }
    let inv = 127.0 / max;
    let qi = q
        .iter()
        .map(|&x| (x.into() * inv).round().clamp(-127.0, 127.0) as i8)
        .collect();
    (qi, scale)
}

/// Integer dot product over two equal-length `i8` vectors, accumulated in `i32` (#424, #672, #743).
/// Uses the kernel picked once by `dot_kernel`.
#[inline]
pub(super) fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    dot_kernel()(a, b)
}

/// Whether the host `x86_64` CPU supports AVX-512 VNNI + VL + BW.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn has_avx512vnni() -> bool {
    std::arch::is_x86_feature_detected!("avx512vnni")
        && std::arch::is_x86_feature_detected!("avx512vl")
        && std::arch::is_x86_feature_detected!("avx512bw")
}

/// The best dot kernel this CPU can run, detected once per process (#216, #962): AVX-512 VNNI, then
/// AVX-VNNI, then AVX2 on `x86_64`, dotprod then baseline NEON on `aarch64`, scalar elsewhere.
/// Scans resolve it once and call the pointer for every row.
pub(super) type DotFn = fn(&[i8], &[i8]) -> i32;

pub(super) fn dot_kernel() -> DotFn {
    static KERNEL: std::sync::OnceLock<DotFn> = std::sync::OnceLock::new();
    *KERNEL.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            if has_avx512vnni() {
                return dot_i8_avx512vnni_dispatch;
            }
            if std::arch::is_x86_feature_detected!("avxvnni") {
                return dot_i8_vnni_dispatch;
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                return dot_i8_avx2_dispatch;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("dotprod") {
                return dot_i8_dotprod_dispatch;
            }
            return dot_i8_neon_checked;
        }
        #[cfg(not(target_arch = "aarch64"))]
        dot_i8_scalar
    })
}

pub(super) type DotQueryFn = fn(&[i8], &[i8], i32) -> i32;

/// Returns a pre-resolved query-hoisted dot kernel when AVX-512 VNNI or AVX-VNNI is active, so row
/// loops can hoist `sum(qi)` out of VNNI dot products without per-row feature detection.
pub(super) fn dot_query_vnni_kernel() -> Option<DotQueryFn> {
    static KERNEL: std::sync::OnceLock<Option<DotQueryFn>> = std::sync::OnceLock::new();
    *KERNEL.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            if has_avx512vnni() {
                return Some(dot_i8_avx512vnni_with_sum_dispatch);
            }
            if std::arch::is_x86_feature_detected!("avxvnni") {
                return Some(dot_i8_vnni_with_sum_dispatch);
            }
        }
        None
    })
}

/// Sum of the 32-byte-aligned prefix of `b` used by `dot_i8_vnni_with_sum` and `dot_i8_avx512vnni_with_sum`.
#[inline]
pub(super) fn sum_i8_simd_prefix(b: &[i8]) -> i32 {
    let simd_len = b.len() & !31;
    b[..simd_len].iter().map(|&x| x as i32).sum()
}

#[cfg(target_arch = "x86_64")]
fn dot_i8_avx2_dispatch(a: &[i8], b: &[i8]) -> i32 {
    // SAFETY: only handed out by `dot_kernel` after `is_x86_feature_detected!("avx2")` succeeded.
    unsafe { dot_i8_avx2(a, b) }
}

#[cfg(target_arch = "x86_64")]
fn dot_i8_vnni_dispatch(a: &[i8], b: &[i8]) -> i32 {
    // SAFETY: only handed out by `dot_kernel` after `is_x86_feature_detected!("avxvnni")` succeeded.
    unsafe { dot_i8_vnni(a, b) }
}

#[cfg(target_arch = "x86_64")]
fn dot_i8_vnni_with_sum_dispatch(a: &[i8], b: &[i8], sum_b_simd: i32) -> i32 {
    // SAFETY: only handed out by `dot_query_vnni_kernel` after `is_x86_feature_detected!("avxvnni")` succeeded.
    unsafe { dot_i8_vnni_with_sum(a, b, sum_b_simd) }
}

#[cfg(target_arch = "x86_64")]
fn dot_i8_avx512vnni_dispatch(a: &[i8], b: &[i8]) -> i32 {
    // SAFETY: only handed out by `dot_kernel` after `has_avx512vnni()` succeeded.
    unsafe { dot_i8_avx512vnni(a, b) }
}

#[cfg(target_arch = "x86_64")]
fn dot_i8_avx512vnni_with_sum_dispatch(a: &[i8], b: &[i8], sum_b_simd: i32) -> i32 {
    // SAFETY: only handed out by `dot_query_vnni_kernel` after `has_avx512vnni()` succeeded.
    unsafe { dot_i8_avx512vnni_with_sum(a, b, sum_b_simd) }
}

#[cfg(target_arch = "aarch64")]
fn dot_i8_dotprod_dispatch(a: &[i8], b: &[i8]) -> i32 {
    // SAFETY: only handed out by `dot_kernel` after `is_aarch64_feature_detected!("dotprod")` succeeded.
    unsafe { dot_i8_dotprod(a, b) }
}

/// Safe entry to `dot_i8_avx2`; only used in tests after AVX2 was detected.
#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn dot_i8_avx2_checked(a: &[i8], b: &[i8]) -> i32 {
    assert!(std::arch::is_x86_feature_detected!("avx2"));
    // SAFETY: the assert above guarantees AVX2 is supported.
    unsafe { dot_i8_avx2(a, b) }
}

/// Safe entry to `dot_i8_vnni`; only used in tests after AVX-VNNI was detected.
#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn dot_i8_vnni_checked(a: &[i8], b: &[i8]) -> i32 {
    assert!(std::arch::is_x86_feature_detected!("avxvnni"));
    // SAFETY: the assert above guarantees AVX-VNNI (and AVX2) is supported.
    unsafe { dot_i8_vnni(a, b) }
}

/// Safe entry to `dot_i8_vnni_with_sum`; only used in tests after AVX-VNNI was detected.
#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn dot_i8_vnni_with_sum_checked(a: &[i8], b: &[i8], sum_b_simd: i32) -> i32 {
    assert!(std::arch::is_x86_feature_detected!("avxvnni"));
    // SAFETY: the assert above guarantees AVX-VNNI (and AVX2) is supported.
    unsafe { dot_i8_vnni_with_sum(a, b, sum_b_simd) }
}

/// Safe entry to `dot_i8_avx512vnni`; only used in tests after AVX-512 VNNI+VL+BW was detected.
#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn dot_i8_avx512vnni_checked(a: &[i8], b: &[i8]) -> i32 {
    assert!(has_avx512vnni());
    // SAFETY: the assert above guarantees AVX-512 VNNI, VL, and BW are supported.
    unsafe { dot_i8_avx512vnni(a, b) }
}

/// Safe entry to `dot_i8_avx512vnni_with_sum`; only used in tests after AVX-512 VNNI+VL+BW was detected.
#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn dot_i8_avx512vnni_with_sum_checked(a: &[i8], b: &[i8], sum_b_simd: i32) -> i32 {
    assert!(has_avx512vnni());
    // SAFETY: the assert above guarantees AVX-512 VNNI, VL, and BW are supported.
    unsafe { dot_i8_avx512vnni_with_sum(a, b, sum_b_simd) }
}

/// Safe entry to `dot_i8_neon`.
#[cfg(target_arch = "aarch64")]
pub(super) fn dot_i8_neon_checked(a: &[i8], b: &[i8]) -> i32 {
    // SAFETY: Baseline AArch64 always includes NEON.
    unsafe { dot_i8_neon(a, b) }
}

/// Safe entry to `dot_i8_dotprod`; only used in tests after `dotprod` was detected.
#[cfg(all(test, target_arch = "aarch64"))]
pub(super) fn dot_i8_dotprod_checked(a: &[i8], b: &[i8]) -> i32 {
    assert!(std::arch::is_aarch64_feature_detected!("dotprod"));
    // SAFETY: the assert above guarantees `dotprod` is supported.
    unsafe { dot_i8_dotprod(a, b) }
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
        let (va0, vb0, va1, vb1) = unsafe {
            (
                _mm_loadu_si128(a_ptr.add(i) as *const __m128i),
                _mm_loadu_si128(b_ptr.add(i) as *const __m128i),
                _mm_loadu_si128(a_ptr.add(i + 16) as *const __m128i),
                _mm_loadu_si128(b_ptr.add(i + 16) as *const __m128i),
            )
        };

        let p0 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(va0), _mm256_cvtepi8_epi16(vb0));
        let p1 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(va1), _mm256_cvtepi8_epi16(vb1));
        acc0 = _mm256_add_epi32(acc0, p0);
        acc1 = _mm256_add_epi32(acc1, p1);
        i += 32;
    }

    let mut acc = _mm256_add_epi32(acc0, acc1);
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len <= a.len().min(b.len())` ensures 16 bytes are in-bounds.
        let (va, vb) = unsafe {
            (
                _mm_loadu_si128(a_ptr.add(i) as *const __m128i),
                _mm_loadu_si128(b_ptr.add(i) as *const __m128i),
            )
        };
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

    debug_assert_eq!(a.len(), b.len());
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
        let (va0, vb0, va1, vb1) = unsafe {
            (
                _mm256_loadu_si256(a_ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(b_ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(a_ptr.add(i + 32) as *const __m256i),
                _mm256_loadu_si256(b_ptr.add(i + 32) as *const __m256i),
            )
        };
        dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va0, bias), vb0);
        sum0 = _mm256_dpbusd_avx_epi32(sum0, ones, vb0);
        dot1 = _mm256_dpbusd_avx_epi32(dot1, _mm256_xor_si256(va1, bias), vb1);
        sum1 = _mm256_dpbusd_avx_epi32(sum1, ones, vb1);
        i += 64;
    }
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let (va, vb) = unsafe {
            (
                _mm256_loadu_si256(a_ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(b_ptr.add(i) as *const __m256i),
            )
        };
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

/// AVX-VNNI `i8 x i8 -> i32` dot product with `sum(b[..len & !31])` hoisted out of the row loop.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,avxvnni")]
pub(super) unsafe fn dot_i8_vnni_with_sum(a: &[i8], b: &[i8], sum_b_simd: i32) -> i32 {
    use std::arch::x86_64::{
        __m256i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm_unpackhi_epi64,
        _mm256_add_epi32, _mm256_castsi256_si128, _mm256_dpbusd_avx_epi32,
        _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_set1_epi8, _mm256_setzero_si256,
        _mm256_xor_si256,
    };

    debug_assert_eq!(a.len(), b.len());
    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let bias = _mm256_set1_epi8(i8::MIN);
    let mut dot0 = _mm256_setzero_si256();
    let mut dot1 = _mm256_setzero_si256();
    let mut i = 0usize;

    while i + 64 <= len {
        // SAFETY: `i + 64 <= len <= a.len().min(b.len())` ensures 64 bytes are in-bounds for both `a` and `b`.
        let (va0, vb0, va1, vb1) = unsafe {
            (
                _mm256_loadu_si256(a_ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(b_ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(a_ptr.add(i + 32) as *const __m256i),
                _mm256_loadu_si256(b_ptr.add(i + 32) as *const __m256i),
            )
        };
        dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va0, bias), vb0);
        dot1 = _mm256_dpbusd_avx_epi32(dot1, _mm256_xor_si256(va1, bias), vb1);
        i += 64;
    }
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds for both `a` and `b`.
        let (va, vb) = unsafe {
            (
                _mm256_loadu_si256(a_ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(b_ptr.add(i) as *const __m256i),
            )
        };
        dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va, bias), vb);
        i += 32;
    }

    let dot = _mm256_add_epi32(dot0, dot1);
    let sum128 = _mm_add_epi32(
        _mm256_castsi256_si128(dot),
        _mm256_extracti128_si256::<1>(dot),
    );
    let sum64 = _mm_add_epi32(sum128, _mm_unpackhi_epi64(sum128, sum128));
    let sum32 = _mm_add_epi32(sum64, _mm_shuffle_epi32::<0x01>(sum64));
    let mut total = _mm_cvtsi128_si32(sum32).wrapping_sub(sum_b_simd.wrapping_shl(7));

    while i < len {
        // SAFETY: `i < len <= a.len().min(b.len())`.
        total += unsafe { (*a_ptr.add(i) as i32) * (*b_ptr.add(i) as i32) };
        i += 1;
    }
    total
}

/// AVX-512 VNNI `i8 x i8 -> i32` dot product (#962).
///
/// Uses 512-bit EVEX `vpdpbusd` (`_mm512_dpbusd_epi32`, 128 B/iter unrolled) with a 256-bit EVEX
/// `_mm256_dpbusd_epi32` tail so Zen 4 / Ice Lake–Sapphire Rapids CPUs without VEX `avxvnni` get
/// full-width VNNI throughput and bit-exact parity with `dot_i8_scalar`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]
pub(super) unsafe fn dot_i8_avx512vnni(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::x86_64::{
        __m256i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm_unpackhi_epi64,
        _mm256_add_epi32, _mm256_castsi256_si128, _mm256_dpbusd_epi32, _mm256_extracti128_si256,
        _mm256_loadu_si256, _mm256_setzero_si256, _mm256_slli_epi32, _mm256_sub_epi32,
        _mm256_xor_si256, _mm512_add_epi32, _mm512_castsi512_si256, _mm512_dpbusd_epi32,
        _mm512_extracti64x4_epi64, _mm512_loadu_si512, _mm512_set1_epi8, _mm512_setzero_si512,
        _mm512_slli_epi32, _mm512_sub_epi32, _mm512_xor_si512,
    };

    debug_assert_eq!(a.len(), b.len());
    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let bias512 = _mm512_set1_epi8(i8::MIN);
    let ones512 = _mm512_set1_epi8(1);
    let mut dot0 = _mm512_setzero_si512();
    let mut dot1 = _mm512_setzero_si512();
    let mut sum0 = _mm512_setzero_si512();
    let mut sum1 = _mm512_setzero_si512();
    let mut i = 0usize;

    while i + 128 <= len {
        // SAFETY: `i + 128 <= len <= a.len().min(b.len())` ensures 128 bytes are in-bounds.
        let (va0, vb0, va1, vb1) = unsafe {
            (
                _mm512_loadu_si512(a_ptr.add(i).cast()),
                _mm512_loadu_si512(b_ptr.add(i).cast()),
                _mm512_loadu_si512(a_ptr.add(i + 64).cast()),
                _mm512_loadu_si512(b_ptr.add(i + 64).cast()),
            )
        };
        dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va0, bias512), vb0);
        sum0 = _mm512_dpbusd_epi32(sum0, ones512, vb0);
        dot1 = _mm512_dpbusd_epi32(dot1, _mm512_xor_si512(va1, bias512), vb1);
        sum1 = _mm512_dpbusd_epi32(sum1, ones512, vb1);
        i += 128;
    }
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len <= a.len().min(b.len())` ensures 64 bytes are in-bounds.
        let (va, vb) = unsafe {
            (
                _mm512_loadu_si512(a_ptr.add(i).cast()),
                _mm512_loadu_si512(b_ptr.add(i).cast()),
            )
        };
        dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va, bias512), vb);
        sum0 = _mm512_dpbusd_epi32(sum0, ones512, vb);
        i += 64;
    }

    let dot512 = _mm512_add_epi32(dot0, dot1);
    let sum512 = _mm512_add_epi32(sum0, sum1);
    let acc512 = _mm512_sub_epi32(dot512, _mm512_slli_epi32::<7>(sum512));
    let mut acc256 = _mm256_add_epi32(
        _mm512_castsi512_si256(acc512),
        _mm512_extracti64x4_epi64::<1>(acc512),
    );

    if i + 32 <= len {
        let bias256 = _mm512_castsi512_si256(bias512);
        let ones256 = _mm512_castsi512_si256(ones512);
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let (va, vb) = unsafe {
            (
                _mm256_loadu_si256(a_ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(b_ptr.add(i) as *const __m256i),
            )
        };
        let d256 = _mm256_dpbusd_epi32(_mm256_setzero_si256(), _mm256_xor_si256(va, bias256), vb);
        let s256 = _mm256_dpbusd_epi32(_mm256_setzero_si256(), ones256, vb);
        acc256 = _mm256_add_epi32(acc256, _mm256_sub_epi32(d256, _mm256_slli_epi32::<7>(s256)));
        i += 32;
    }

    let sum128 = _mm_add_epi32(
        _mm256_castsi256_si128(acc256),
        _mm256_extracti128_si256::<1>(acc256),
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

/// AVX-512 VNNI `i8 x i8 -> i32` dot product with `sum(b[..len & !31])` hoisted out of the row loop (#962).
///
/// Processes 128-byte and 64-byte ZMM steps followed by an optional 32-byte EVEX YMM step so the
/// biased SIMD prefix is always `0..(len & !31)`, matching [`sum_i8_simd_prefix`].
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]
pub(super) unsafe fn dot_i8_avx512vnni_with_sum(a: &[i8], b: &[i8], sum_b_simd: i32) -> i32 {
    use std::arch::x86_64::{
        __m256i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm_unpackhi_epi64,
        _mm256_add_epi32, _mm256_castsi256_si128, _mm256_dpbusd_epi32, _mm256_extracti128_si256,
        _mm256_loadu_si256, _mm256_xor_si256, _mm512_add_epi32, _mm512_castsi512_si256,
        _mm512_dpbusd_epi32, _mm512_extracti64x4_epi64, _mm512_loadu_si512, _mm512_set1_epi8,
        _mm512_setzero_si512, _mm512_xor_si512,
    };

    debug_assert_eq!(a.len(), b.len());
    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let bias512 = _mm512_set1_epi8(i8::MIN);
    let mut dot0 = _mm512_setzero_si512();
    let mut dot1 = _mm512_setzero_si512();
    let mut i = 0usize;

    while i + 128 <= len {
        // SAFETY: `i + 128 <= len <= a.len().min(b.len())` ensures 128 bytes are in-bounds.
        let (va0, vb0, va1, vb1) = unsafe {
            (
                _mm512_loadu_si512(a_ptr.add(i).cast()),
                _mm512_loadu_si512(b_ptr.add(i).cast()),
                _mm512_loadu_si512(a_ptr.add(i + 64).cast()),
                _mm512_loadu_si512(b_ptr.add(i + 64).cast()),
            )
        };
        dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va0, bias512), vb0);
        dot1 = _mm512_dpbusd_epi32(dot1, _mm512_xor_si512(va1, bias512), vb1);
        i += 128;
    }
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len <= a.len().min(b.len())` ensures 64 bytes are in-bounds.
        let (va, vb) = unsafe {
            (
                _mm512_loadu_si512(a_ptr.add(i).cast()),
                _mm512_loadu_si512(b_ptr.add(i).cast()),
            )
        };
        dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va, bias512), vb);
        i += 64;
    }

    let dot512 = _mm512_add_epi32(dot0, dot1);
    let mut dot256 = _mm256_add_epi32(
        _mm512_castsi512_si256(dot512),
        _mm512_extracti64x4_epi64::<1>(dot512),
    );
    if i + 32 <= len {
        let bias256 = _mm512_castsi512_si256(bias512);
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let (va, vb) = unsafe {
            (
                _mm256_loadu_si256(a_ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(b_ptr.add(i) as *const __m256i),
            )
        };
        dot256 = _mm256_dpbusd_epi32(dot256, _mm256_xor_si256(va, bias256), vb);
        i += 32;
    }

    let sum128 = _mm_add_epi32(
        _mm256_castsi256_si128(dot256),
        _mm256_extracti128_si256::<1>(dot256),
    );
    let sum64 = _mm_add_epi32(sum128, _mm_unpackhi_epi64(sum128, sum128));
    let sum32 = _mm_add_epi32(sum64, _mm_shuffle_epi32::<0x01>(sum64));
    let mut total = _mm_cvtsi128_si32(sum32).wrapping_sub(sum_b_simd.wrapping_shl(7));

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
        let (va0, vb0, va1, vb1) = unsafe {
            (
                vld1q_s8(a_ptr.add(i)),
                vld1q_s8(b_ptr.add(i)),
                vld1q_s8(a_ptr.add(i + 16)),
                vld1q_s8(b_ptr.add(i + 16)),
            )
        };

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
        let (va, vb) = unsafe { (vld1q_s8(a_ptr.add(i)), vld1q_s8(b_ptr.add(i))) };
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

/// AArch64 `dotprod` (`vdotq_s32`) `i8 x i8 -> i32` dot product (#604).
///
/// Accumulates 4-element `i8` dot products directly into `i32` lanes (`(-128) * (-128) * 4 = 65,536`
/// per lane per step), avoiding any `i16` intermediate overflow.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "dotprod")]
pub(super) unsafe fn dot_i8_dotprod(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::aarch64::*;

    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut acc0 = vdupq_n_s32(0);
    let mut acc1 = vdupq_n_s32(0);
    let mut acc2 = vdupq_n_s32(0);
    let mut acc3 = vdupq_n_s32(0);
    let mut i = 0usize;

    while i + 64 <= len {
        // SAFETY: `i + 64 <= len <= a.len().min(b.len())` ensures 64 bytes are in-bounds.
        let (va0, vb0, va1, vb1, va2, vb2, va3, vb3) = unsafe {
            (
                vld1q_s8(a_ptr.add(i)),
                vld1q_s8(b_ptr.add(i)),
                vld1q_s8(a_ptr.add(i + 16)),
                vld1q_s8(b_ptr.add(i + 16)),
                vld1q_s8(a_ptr.add(i + 32)),
                vld1q_s8(b_ptr.add(i + 32)),
                vld1q_s8(a_ptr.add(i + 48)),
                vld1q_s8(b_ptr.add(i + 48)),
            )
        };
        acc0 = vdotq_s32(acc0, va0, vb0);
        acc1 = vdotq_s32(acc1, va1, vb1);
        acc2 = vdotq_s32(acc2, va2, vb2);
        acc3 = vdotq_s32(acc3, va3, vb3);
        i += 64;
    }

    let mut acc = vaddq_s32(vaddq_s32(acc0, acc1), vaddq_s32(acc2, acc3));
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len <= a.len().min(b.len())` ensures 16 bytes are in-bounds.
        let (va, vb) = unsafe { (vld1q_s8(a_ptr.add(i)), vld1q_s8(b_ptr.add(i))) };
        acc = vdotq_s32(acc, va, vb);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::DIM;
    use crate::semantic::cache::{Matrix, SigStore};
    use crate::semantic::fuse::Dense;
    use std::sync::Arc;

    fn check_f32_parity(current: &[&[f32]], reference: &[Vec<f64>]) -> f64 {
        assert_eq!(current.len(), reference.len());
        let mut min_cosine = 1.0f64;
        for (&v, old) in current.iter().zip(reference) {
            assert_eq!(v.len(), old.len());
            let dot = v
                .iter()
                .zip(old)
                .map(|(&a, b)| f64::from(a) * b)
                .sum::<f64>();
            let norm = v.iter().map(|&a| f64::from(a).powi(2)).sum::<f64>();
            let old_norm = old.iter().map(|b| b * b).sum::<f64>();
            let cosine = dot / (norm * old_norm).sqrt();
            assert!(cosine >= 0.999999, "cosine {cosine}");
            min_cosine = min_cosine.min(cosine);
            let mut blob = Vec::new();
            quantize_into(v, &mut blob);
            assert_eq!(blob_i8(&blob), blob_i8(&quantize(old)), "i8 components");
            assert_eq!(
                quantize_query(v).0,
                quantize_query_values(old).0,
                "query i8 components"
            );
        }
        min_cosine
    }

    fn rank_by_int8(documents: &[Vec<u8>], (qi, qs): (Vec<i8>, f32)) -> Vec<usize> {
        let mut scored: Vec<_> = documents
            .iter()
            .enumerate()
            .map(|(i, blob)| {
                (
                    i,
                    dot_i8(blob_i8(blob), &qi) as f32 * (qs * check_blob(blob).unwrap()),
                )
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        scored.into_iter().map(|(i, _)| i).collect()
    }

    #[test]
    fn non_finite_queries_never_give_a_non_finite_scale() {
        for bad in [f64::INFINITY, f64::NEG_INFINITY, 1e300] {
            let (qi, scale) = quantize_query_values(&[0.5, bad, -0.5]);
            assert_eq!((qi, scale), (vec![0i8; 3], 0.0), "{bad}");
        }
        // NaN has no magnitude: it counts as zero and the other components keep their scale.
        let (qi, scale) = quantize_query_values(&[1.0, f64::NAN]);
        assert_eq!((qi, scale), (vec![127, 0], (1.0f64 / 127.0) as f32));
        assert_eq!(quantize_query_values(&[f64::NAN]), (vec![0], 0.0));
        assert_eq!(quantize_query(&[f32::INFINITY, 1.0]), (vec![0, 0], 0.0));
    }

    #[test]
    fn non_finite_vectors_emit_finite_zeroed_blobs() {
        let expected = {
            let mut b = Vec::with_capacity(7);
            b.extend_from_slice(&1.0_f32.to_le_bytes());
            b.extend_from_slice(&[0u8; 3]);
            b
        };
        for bad in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 1e41, 1e300] {
            assert_eq!(quantize(&[0.5, bad, -0.5]), expected, "{bad}");
        }
        assert_eq!(quantize(&[0.5_f32, f32::INFINITY, -0.5_f32]), expected);
        assert_eq!(quantize(&[0.5_f32, f32::NAN, -0.5_f32]), expected);
        assert_eq!(quantize(&[0.0_f64, 0.0, 0.0]), expected);
        // Subnormal positive max underflows `(max / 127.0) as f32` to 0.0; must emit the zeroed blob, not scale=0.0 with ±127 bytes (#1283).
        assert_eq!(quantize(&[1e-45_f64, -1e-45, 0.0]), expected);
        assert_eq!(
            quantize_query_values(&[1e-45_f64, -1e-45, 0.0]),
            (vec![0i8; 3], 0.0)
        );
        let mut buf = Vec::new();
        quantize_into(&[f32::INFINITY, 1.0, -1.0], &mut buf);
        assert_eq!(buf, expected);
    }

    #[test]
    fn flat_f32_keeps_cosine_int8_components_ranking_and_recipe() {
        let reference: Vec<Vec<f64>> = [
            [1.0, 0.51, -0.51, 0.27],
            [-0.51, 1.0, 0.27, 0.51],
            [-0.51, -0.51, 1.0, -0.27],
        ]
        .iter()
        .map(|row| {
            let norm = row.iter().map(|x| x * x).sum::<f64>().sqrt();
            row.iter().map(|x| x / norm).collect()
        })
        .collect();
        let narrowed: Vec<Vec<f32>> = reference
            .iter()
            .map(|row| row.iter().map(|&x| x as f32).collect())
            .collect();
        let current: Vec<_> = narrowed.iter().map(Vec::as_slice).collect();
        check_f32_parity(&current, &reference);
        let before: Vec<_> = reference.iter().map(|v| quantize(v)).collect();
        let after: Vec<_> = current.iter().map(|v| quantize(v)).collect();
        assert_eq!(blob_i8(&after[0]), &[127, 65, -65, 34]);
        for (&q, old) in current.iter().zip(&reference) {
            assert_eq!(
                rank_by_int8(&after, quantize_query(q)),
                rank_by_int8(&before, quantize_query_values(old)),
            );
        }
        assert_eq!(
            crate::semantic::embedding_recipe(),
            "d69ec768e02c6700472d7d8fed979fa67f576b276f939eee792a9d392ecfcccb"
        );
    }

    /// The reference file contains pre-ABI-v2 `footnote embed` outputs for the same texts and model
    /// artifacts. Use an isolated plugin state containing the newly built GGUF runtime.
    #[cfg(feature = "llama")]
    #[test]
    #[ignore = "requires shipped ONNX/GGUF models, ABI v2 runtime, and FOOTNOTE_TEST_F64_GOLDEN"]
    fn shipped_models_match_f64_golden() {
        #[derive(serde::Deserialize)]
        struct Golden {
            model: std::path::PathBuf,
            documents: Vec<String>,
            queries: Vec<String>,
            document_vectors: Vec<Vec<f64>>,
            query_vectors: Vec<Vec<f64>>,
        }
        let path = std::env::var_os("FOOTNOTE_TEST_F64_GOLDEN").unwrap();
        let models: Vec<Golden> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for name in ["bekko-a8m", "gte-small", "jina-v5-nano"] {
            let golden = models.iter().find(|g| g.model.ends_with(name)).unwrap();
            let mut encoder = crate::encoder::Encoder::load(&golden.model).unwrap();
            let docs = encoder.encode(&golden.documents, "passage").unwrap();
            let queries = encoder.encode(&golden.queries, "query").unwrap();
            let cosine_docs = check_f32_parity(
                &docs.vectors.rows().collect::<Vec<_>>(),
                &golden.document_vectors,
            );
            let cosine_queries = check_f32_parity(
                &queries.vectors.rows().collect::<Vec<_>>(),
                &golden.query_vectors,
            );
            let before: Vec<_> = golden
                .document_vectors
                .iter()
                .map(|v| quantize(v))
                .collect();
            let after: Vec<_> = docs.vectors.rows().map(quantize).collect();
            for (q, old) in queries.vectors.rows().zip(&golden.query_vectors) {
                assert_eq!(
                    rank_by_int8(&after, quantize_query(q)),
                    rank_by_int8(&before, quantize_query_values(old)),
                    "{name}: ranking delta",
                );
            }
            eprintln!(
                "{name}: min cosine {}, {} rankings matched",
                cosine_docs.min(cosine_queries),
                queries.vectors.len()
            );
        }
    }

    #[test]
    fn int8_round_trip_keeps_the_cosine_within_a_percent() {
        let mut v: Vec<f64> = (0..DIM)
            .map(|i| ((i * 37 % 101) as f64 - 50.0) / 50.0)
            .collect();
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        v.iter_mut().for_each(|x| *x /= norm);
        let blob = quantize(&v);
        assert_eq!(blob.len(), 4 + DIM);
        let cos = dot_q(&blob, &v).unwrap();
        assert!((cos - 1.0).abs() < 0.01, "{cos}");
        assert!(dot_q(&blob[..10], &v).is_err());
        assert!(dot_q(&[0u8; 4 + DIM], &v).is_err()); // zero scale
        let mut zero = quantize(&v);
        zero[4..].fill(0);
        assert!(dot_q(&zero, &v).is_err()); // zero norm
    }

    /// #216: every dot kernel this CPU can run, plus the dispatched one, matches `dot_i8_scalar` bit-for-bit on
    /// edge values (-128, 127, 0) and seeded random vectors, for every length `0..=257` (all unaligned tails).
    #[test]
    fn dot_kernels_match_scalar_for_every_length() {
        let mut kernels: Vec<(&str, DotFn)> = vec![("dispatched", dot_kernel())];
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                kernels.push(("avx2", dot_i8_avx2_checked));
            }
            if std::arch::is_x86_feature_detected!("avxvnni") {
                kernels.push(("avx-vnni", dot_i8_vnni_checked));
            }
            if has_avx512vnni() {
                kernels.push(("avx512-vnni", dot_i8_avx512vnni_checked));
            }
        }
        #[cfg(target_arch = "aarch64")]
        kernels.push(("neon", dot_i8_neon_checked));

        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || -> i8 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 56) as u8 as i8
        };
        let extremes = [i8::MIN, i8::MAX, 0, -1, 1];
        for len in 0..=257usize {
            let random_a: Vec<i8> = (0..len).map(|_| rnd()).collect();
            let random_b: Vec<i8> = (0..len).map(|_| rnd()).collect();
            let mixed_a: Vec<i8> = (0..len).map(|i| extremes[i % 5]).collect();
            let mixed_b: Vec<i8> = (0..len).map(|i| extremes[(i / 3 + 2) % 5]).collect();
            let pairs: Vec<(Vec<i8>, Vec<i8>)> = vec![
                (random_a.clone(), random_b.clone()),
                (vec![i8::MIN; len], vec![i8::MIN; len]),
                (vec![i8::MIN; len], vec![i8::MAX; len]),
                (vec![i8::MAX; len], vec![i8::MAX; len]),
                (vec![0; len], random_b),
                (mixed_a, mixed_b),
            ];
            for (a, b) in &pairs {
                let want = dot_i8_scalar(a, b);
                for (name, k) in &kernels {
                    assert_eq!(k(a, b), want, "{name} len={len}");
                    // Offset by one byte: an unaligned start.
                    if len > 0 {
                        assert_eq!(
                            k(&a[1..], &b[1..]),
                            dot_i8_scalar(&a[1..], &b[1..]),
                            "{name} len={len} offset"
                        );
                    }
                }
            }
        }
    }

    /// #424, #743: `dot_i8` (runtime-dispatched AVX2 on `x86_64`, baseline NEON on `aarch64`)
    /// matches `dot_i8_scalar` bit-for-bit across `i8::MIN..=i8::MAX`, unaligned slices, and
    /// non-32-multiple dimensions.
    #[test]
    fn dot_i8_exact_parity_edge_values_and_unaligned() {
        // 1. All 256 values of i8::MIN..=i8::MAX paired with extremes.
        let all_vals: Vec<i8> = (i8::MIN..=i8::MAX).collect();
        let all_min = vec![i8::MIN; all_vals.len()];
        let all_max = vec![i8::MAX; all_vals.len()];
        let all_zero = vec![0i8; all_vals.len()];
        assert_eq!(
            dot_i8(&all_vals, &all_vals),
            dot_i8_scalar(&all_vals, &all_vals)
        );
        assert_eq!(
            dot_i8(&all_vals, &all_min),
            dot_i8_scalar(&all_vals, &all_min)
        );
        assert_eq!(
            dot_i8(&all_vals, &all_max),
            dot_i8_scalar(&all_vals, &all_max)
        );
        assert_eq!(
            dot_i8(&all_min, &all_min),
            dot_i8_scalar(&all_min, &all_min)
        );
        assert_eq!(
            dot_i8(&all_min, &all_max),
            dot_i8_scalar(&all_min, &all_max)
        );
        assert_eq!(dot_i8(&all_vals, &all_zero), 0);

        // 2. Specifically test (-128)*(-128)*2 = 32,768 (would overflow i16 if not widened).
        let min32 = vec![i8::MIN; 32];
        assert_eq!(dot_i8(&min32, &min32), 32 * 128 * 128);
        assert_eq!(dot_i8(&min32, &min32), dot_i8_scalar(&min32, &min32));

        // 3. Non-32-multiple lengths & unaligned slice offsets.
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next_i8 = || -> i8 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 56) as i8
        };
        let buf_a: Vec<i8> = (0..800).map(|_| next_i8()).collect();
        let buf_b: Vec<i8> = (0..800).map(|_| next_i8()).collect();
        for offset_a in 0..4 {
            for offset_b in 0..4 {
                for &len in &[
                    0usize, 1, 2, 3, 15, 16, 17, 31, 32, 33, 63, 64, 65, 97, 383, 384, 385, 767,
                    768, 769,
                ] {
                    let a = &buf_a[offset_a..offset_a + len];
                    let b = &buf_b[offset_b..offset_b + len];
                    assert_eq!(
                        dot_i8(a, b),
                        dot_i8_scalar(a, b),
                        "mismatch at offset_a={offset_a}, offset_b={offset_b}, len={len}"
                    );
                }
            }
        }
    }

    /// Release-mode benchmark for #424: scalar `dot_i8_scalar` vs runtime-dispatched AVX2 `dot_i8`
    /// on both microbenchmark and `N = 50,000` `Dense::scan` (`dim = 384` and `768`) under `opt-level = "z"`.
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release -p footnote-search bench_simd_dot_i8_424 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_simd_dot_i8_424() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_simd_dot_i8_424 (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        let avx2_detected = {
            #[cfg(target_arch = "x86_64")]
            {
                std::arch::is_x86_feature_detected!("avx2")
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                false
            }
        };
        let n = 50_000usize;
        let rounds = 15usize;
        let warmup = 2usize;
        let mut results_json = Vec::new();

        for &dim in &[384usize, 768usize] {
            let mut state = 0xfeed_face_cafe_beefu64 ^ (dim as u64);
            let mut next_f64 = || -> f64 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
                bits * 2.0 - 1.0
            };
            let mut unit_vec = || -> Vec<f32> {
                let mut v: Vec<f64> = (0..dim).map(|_| next_f64()).collect();
                let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
                for x in &mut v {
                    *x /= norm;
                }
                v.into_iter().map(|x| x as f32).collect()
            };

            let q = unit_vec();
            let (qi, _) = quantize_query(&q);
            let mut keys = Vec::with_capacity(n);
            let mut sigs = SigStore::with_capacity(n);
            let mut scale = Vec::with_capacity(n);
            let mut q_data = Vec::with_capacity(n * dim);
            for i in 0..n {
                let v = unit_vec();
                let blob = quantize(&v);
                scale.push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                q_data.extend(blob[4..].iter().map(|&b| b as i8));
                keys.push((0u8, i as i64));
                sigs.push("s");
            }
            let mat = Arc::new(Matrix {
                dim,
                keys,
                sigs,
                scale,
                q: q_data,
            });

            // Verify bit-exact parity across all 50,000 rows.
            for j in 0..n {
                let row = &mat.q[j * dim..(j + 1) * dim];
                assert_eq!(dot_i8(row, &qi), dot_i8_scalar(row, &qi));
            }

            // 1. Microbenchmark: 50,000 dot products
            let mut micro_scalar_ms = Vec::with_capacity(rounds);
            let mut micro_avx2_ms = Vec::with_capacity(rounds);
            let mut out_s = vec![0i32; n];
            let mut out_a = vec![0i32; n];

            for r in 0..(warmup + rounds) {
                let t0 = std::time::Instant::now();
                for j in 0..n {
                    let row = &mat.q[j * dim..(j + 1) * dim];
                    out_s[j] = dot_i8_scalar(row, &qi);
                }
                std::hint::black_box(&out_s);
                let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                let t1 = std::time::Instant::now();
                for j in 0..n {
                    let row = &mat.q[j * dim..(j + 1) * dim];
                    out_a[j] = dot_i8(row, &qi);
                }
                std::hint::black_box(&out_a);
                let dt_a = t1.elapsed().as_secs_f64() * 1000.0;

                assert_eq!(out_s, out_a);
                if r >= warmup {
                    micro_scalar_ms.push(dt_s);
                    micro_avx2_ms.push(dt_a);
                }
            }

            // 2. End-to-end Dense::scan(N = 50,000)
            let mut scan_scalar_ms = Vec::with_capacity(rounds);
            let mut scan_avx2_ms = Vec::with_capacity(rounds);
            let mats = [Arc::clone(&mat)];
            let qvecs = [q.clone()];

            for r in 0..(warmup + rounds) {
                let t0 = std::time::Instant::now();
                let d0 = Dense::scan_with_dot(&mats, &qvecs, None, |_, _| true, dot_i8_scalar);
                std::hint::black_box(&d0);
                let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                let t1 = std::time::Instant::now();
                let d1 = Dense::scan_with_dot(&mats, &qvecs, None, |_, _| true, dot_i8);
                std::hint::black_box(&d1);
                let dt_a = t1.elapsed().as_secs_f64() * 1000.0;

                assert_eq!(d0.cos, d1.cos);
                assert_eq!(d0.z, d1.z);
                if r >= warmup {
                    scan_scalar_ms.push(dt_s);
                    scan_avx2_ms.push(dt_a);
                }
            }

            let stats = |v: &[f64]| -> (f64, f64, f64, f64) {
                let mut s = v.to_vec();
                s.sort_by(|a, b| a.total_cmp(b));
                let med = s[s.len() / 2];
                let p95 = s[((s.len() as f64 * 0.95).ceil() as usize)
                    .saturating_sub(1)
                    .min(s.len() - 1)];
                (med, p95, s[0], s[s.len() - 1])
            };
            let (ms_med, ms_p95, ms_min, ms_max) = stats(&micro_scalar_ms);
            let (ma_med, ma_p95, ma_min, ma_max) = stats(&micro_avx2_ms);
            let (ss_med, ss_p95, ss_min, ss_max) = stats(&scan_scalar_ms);
            let (sa_med, sa_p95, sa_min, sa_max) = stats(&scan_avx2_ms);

            println!(
                "BENCH_DIM_{dim}: avx2={avx2_detected} micro_scalar_med={ms_med:.3} micro_avx2_med={ma_med:.3} micro_speedup={:.3}x scan_scalar_med={ss_med:.3} scan_avx2_med={sa_med:.3} scan_speedup={:.3}x",
                ms_med / ma_med,
                ss_med / sa_med
            );

            let fmt_arr = |v: &[f64]| -> String {
                let items: Vec<String> = v.iter().map(|x| format!("{x:.4}")).collect();
                format!("[{}]", items.join(", "))
            };
            results_json.push(format!(
                concat!(
                    "    {{\n",
                    "      \"dim\": {},\n",
                    "      \"n\": {},\n",
                    "      \"rounds\": {},\n",
                    "      \"bit_exact_parity\": true,\n",
                    "      \"micro\": {{\n",
                    "        \"scalar_ms\": {{\"median\": {:.4}, \"p95\": {:.4}, \"min\": {:.4}, \"max\": {:.4}, \"runs\": {}}},\n",
                    "        \"avx2_ms\": {{\"median\": {:.4}, \"p95\": {:.4}, \"min\": {:.4}, \"max\": {:.4}, \"runs\": {}}},\n",
                    "        \"median_speedup\": {:.4}\n",
                    "      }},\n",
                    "      \"dense_scan\": {{\n",
                    "        \"scalar_ms\": {{\"median\": {:.4}, \"p95\": {:.4}, \"min\": {:.4}, \"max\": {:.4}, \"runs\": {}}},\n",
                    "        \"avx2_ms\": {{\"median\": {:.4}, \"p95\": {:.4}, \"min\": {:.4}, \"max\": {:.4}, \"runs\": {}}},\n",
                    "        \"median_speedup\": {:.4}\n",
                    "      }}\n",
                    "    }}"
                ),
                dim, n, rounds,
                ms_med, ms_p95, ms_min, ms_max, fmt_arr(&micro_scalar_ms),
                ma_med, ma_p95, ma_min, ma_max, fmt_arr(&micro_avx2_ms),
                ms_med / ma_med,
                ss_med, ss_p95, ss_min, ss_max, fmt_arr(&scan_scalar_ms),
                sa_med, sa_p95, sa_min, sa_max, fmt_arr(&scan_avx2_ms),
                ss_med / sa_med,
            ));
        }

        println!("RECEIPT_JSON_BEGIN");
        println!(
            "{{\n  \"issue\": 424,\n  \"date\": \"2026-11-25\",\n  \"profile\": \"release (opt-level = \\\"z\\\", lto = \\\"thin\\\", codegen-units = 1)\",\n  \"avx2_detected\": {avx2_detected},\n  \"benchmarks\": [\n{}\n  ]\n}}",
            results_json.join(",\n")
        );
        println!("RECEIPT_JSON_END");
    }

    #[test]
    fn check_blob_integer_dot_validates_norm_bounds() {
        let unit: Vec<f64> = (0..DIM).map(|i| if i == 0 { 1.0 } else { 0.1 }).collect();
        let norm = unit.iter().map(|x| x * x).sum::<f64>().sqrt();
        let unit: Vec<f64> = unit.into_iter().map(|x| x / norm).collect();
        let valid_blob = quantize(&unit);
        assert!(check_blob(&valid_blob).is_ok());

        let orig_scale = f32::from_le_bytes(valid_blob[..4].try_into().unwrap());
        let with_scale = |factor: f32| {
            let mut b = valid_blob.clone();
            b[..4].copy_from_slice(&(orig_scale * factor).to_le_bytes());
            b
        };
        assert!(check_blob(&with_scale(0.97)).is_ok());
        assert!(check_blob(&with_scale(1.03)).is_ok());
        assert!(check_blob(&with_scale(0.90)).is_err());
        assert!(check_blob(&with_scale(1.10)).is_err());
        assert!(check_blob(&with_scale(-1.0)).is_err());
        assert!(check_blob(&with_scale(0.0)).is_err());
        let mut nan_blob = valid_blob.clone();
        nan_blob[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(check_blob(&nan_blob).is_err());
    }

    #[test]
    fn dot_kernel_matches_scalar_across_lengths_and_extremes() {
        let kernel = dot_kernel();
        assert_eq!(kernel(&[], &[]), 0);
        for len in [0, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 384, 768] {
            let a: Vec<i8> = (0..len)
                .map(|i| ((i * 29 + 11) % 255) as i32 as i8)
                .collect();
            let b: Vec<i8> = (0..len)
                .map(|i| ((i * 53 + 7) % 255) as i32 as i8)
                .collect();
            assert_eq!(kernel(&a, &b), dot_i8_scalar(&a, &b), "len={len}");

            let mins_a = vec![i8::MIN; len];
            let mins_b = vec![i8::MIN; len];
            assert_eq!(
                kernel(&mins_a, &mins_b),
                dot_i8_scalar(&mins_a, &mins_b),
                "i8::MIN len={len}"
            );
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn dot_i8_dotprod_matches_scalar_when_supported() {
        if !std::arch::is_aarch64_feature_detected!("dotprod") {
            return;
        }
        assert_eq!(dot_i8_dotprod_checked(&[], &[]), 0);
        for len in [0, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 384, 768] {
            let a: Vec<i8> = (0..len)
                .map(|i| ((i * 29 + 11) % 255) as i32 as i8)
                .collect();
            let b: Vec<i8> = (0..len)
                .map(|i| ((i * 53 + 7) % 255) as i32 as i8)
                .collect();
            assert_eq!(
                dot_i8_dotprod_checked(&a, &b),
                dot_i8_scalar(&a, &b),
                "len={len}"
            );

            let mins_a = vec![i8::MIN; len];
            let mins_b = vec![i8::MIN; len];
            assert_eq!(
                dot_i8_dotprod_checked(&mins_a, &mins_b),
                dot_i8_scalar(&mins_a, &mins_b),
                "i8::MIN len={len}"
            );
        }
    }

    /// #962: AVX-512 VNNI and query-hoisted VNNI kernels match `dot_i8_scalar` bit-for-bit across
    /// every length `0..=768` (including all 32/64/128-byte boundaries, unaligned starts, and `i8::MIN`).
    #[test]
    fn dot_i8_vnni_and_avx512vnni_match_scalar_0_to_768() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || -> i8 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 56) as u8 as i8
        };
        let buf_a: Vec<i8> = (0..770).map(|_| rnd()).collect();
        let buf_b: Vec<i8> = (0..770).map(|_| rnd()).collect();
        let mins = vec![i8::MIN; 768];
        let maxs = vec![i8::MAX; 768];

        let query_vnni = dot_query_vnni_kernel();
        let dispatched = dot_kernel();

        for len in 0..=768usize {
            let a = &buf_a[..len];
            let b = &buf_b[..len];
            let want = dot_i8_scalar(a, b);
            assert_eq!(dispatched(a, b), want, "dispatched len={len}");
            let sum_b = sum_i8_simd_prefix(b);
            if let Some(qfn) = query_vnni {
                assert_eq!(qfn(a, b, sum_b), want, "query_vnni len={len}");
            }

            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("avxvnni") {
                    assert_eq!(
                        dot_i8_vnni_with_sum_checked(a, b, sum_b),
                        want,
                        "avxvnni_with_sum len={len}"
                    );
                }
                if has_avx512vnni() {
                    assert_eq!(
                        dot_i8_avx512vnni_checked(a, b),
                        want,
                        "avx512vnni len={len}"
                    );
                    assert_eq!(
                        dot_i8_avx512vnni_with_sum_checked(a, b, sum_b),
                        want,
                        "avx512vnni_with_sum len={len}"
                    );
                    // Unaligned start + extreme values.
                    let a_off = &buf_a[1..1 + len];
                    let b_off = &buf_b[1..1 + len];
                    let want_off = dot_i8_scalar(a_off, b_off);
                    let sum_b_off = sum_i8_simd_prefix(b_off);
                    assert_eq!(
                        dot_i8_avx512vnni_checked(a_off, b_off),
                        want_off,
                        "avx512vnni unaligned len={len}"
                    );
                    assert_eq!(
                        dot_i8_avx512vnni_with_sum_checked(a_off, b_off, sum_b_off),
                        want_off,
                        "avx512vnni_with_sum unaligned len={len}"
                    );
                    let ma = &mins[..len];
                    let mb = &maxs[..len];
                    let want_min = dot_i8_scalar(ma, ma);
                    let want_minmax = dot_i8_scalar(ma, mb);
                    assert_eq!(
                        dot_i8_avx512vnni_checked(ma, ma),
                        want_min,
                        "avx512vnni min*min len={len}"
                    );
                    assert_eq!(
                        dot_i8_avx512vnni_with_sum_checked(ma, ma, sum_i8_simd_prefix(ma)),
                        want_min,
                        "avx512vnni_with_sum min*min len={len}"
                    );
                    assert_eq!(
                        dot_i8_avx512vnni_checked(ma, mb),
                        want_minmax,
                        "avx512vnni min*max len={len}"
                    );
                    assert_eq!(
                        dot_i8_avx512vnni_with_sum_checked(ma, mb, sum_i8_simd_prefix(mb)),
                        want_minmax,
                        "avx512vnni_with_sum min*max len={len}"
                    );
                }
            }
        }
    }
}
