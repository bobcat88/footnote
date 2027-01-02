//! Dense scores from the resident matrices or the lexical shortlist, and their fusion with BM25.
use super::cache::{Matrix, SigStore, Verified};
#[cfg(target_arch = "x86_64")]
use super::quant::has_avx512vnni;
use super::quant::{
    blob_i8, blob_norm_sq, check_blob, dot_i8, dot_i8_scalar, dot_kernel, dot_query_vnni_kernel,
    quantize_into, quantize_query, sum_i8_simd_prefix,
};
use super::{PARALLEL_SCAN_MAX_THREADS, PARALLEL_SCAN_THRESHOLD};
use anyhow::{Result, bail};
use rusqlite::Connection;
use rustc_hash::FxHashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Batch scorer for a contiguous range of `mi == 0` rows inside a single `#[target_feature]` entry (#962).
type BatchRowScoreFn = fn(&[i8], usize, &[f32], &[i8], f32, &mut [f32], &[bool]);

fn batch_row_score_kernel() -> BatchRowScoreFn {
    static KERNEL: std::sync::OnceLock<BatchRowScoreFn> = std::sync::OnceLock::new();
    *KERNEL.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            if has_avx512vnni() {
                return score_contiguous_rows_avx512vnni_dispatch;
            }
            if std::arch::is_x86_feature_detected!("avxvnni") {
                return score_contiguous_rows_vnni_dispatch;
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                return score_contiguous_rows_avx2_dispatch;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("dotprod") {
                return score_contiguous_rows_dotprod_dispatch;
            }
            return score_contiguous_rows_neon_dispatch;
        }
        #[cfg(not(target_arch = "aarch64"))]
        score_contiguous_rows_scalar
    })
}

#[cfg(target_arch = "x86_64")]
fn score_contiguous_rows_avx512vnni_dispatch(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    // SAFETY: only handed out by `batch_row_score_kernel` after `has_avx512vnni()` succeeded.
    unsafe { score_contiguous_rows_avx512vnni(q, dim, scales, qi, q_scale, out, valid) }
}

#[cfg(target_arch = "x86_64")]
fn score_contiguous_rows_vnni_dispatch(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    // SAFETY: only handed out by `batch_row_score_kernel` after `is_x86_feature_detected!("avxvnni")` succeeded.
    unsafe { score_contiguous_rows_vnni(q, dim, scales, qi, q_scale, out, valid) }
}

#[cfg(target_arch = "x86_64")]
fn score_contiguous_rows_avx2_dispatch(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    // SAFETY: only handed out by `batch_row_score_kernel` after `is_x86_feature_detected!("avx2")` succeeded.
    unsafe { score_contiguous_rows_avx2(q, dim, scales, qi, q_scale, out, valid) }
}

#[cfg(target_arch = "aarch64")]
fn score_contiguous_rows_dotprod_dispatch(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    // SAFETY: only handed out by `batch_row_score_kernel` after `is_aarch64_feature_detected!("dotprod")` succeeded.
    unsafe { score_contiguous_rows_dotprod(q, dim, scales, qi, q_scale, out, valid) }
}

#[cfg(target_arch = "aarch64")]
fn score_contiguous_rows_neon_dispatch(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    // SAFETY: baseline AArch64 always includes NEON.
    unsafe { score_contiguous_rows_neon(q, dim, scales, qi, q_scale, out, valid) }
}

#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
fn score_contiguous_rows_scalar(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    let rows = scales.len().min(out.len()).min(valid.len());
    if rows == 0 {
        return;
    }
    assert_eq!(qi.len(), dim);
    assert!(rows.checked_mul(dim).is_some_and(|need| q.len() >= need));
    for r in 0..rows {
        if !valid[r] {
            continue;
        }
        let row = &q[r * dim..(r + 1) * dim];
        let d = dot_i8_scalar(row, qi);
        out[r] = (d as f32) * (scales[r] * q_scale);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn score_contiguous_rows_avx2(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_loadu_si128, _mm_shuffle_epi32,
        _mm_unpackhi_epi64, _mm256_add_epi32, _mm256_castsi256_si128, _mm256_cvtepi8_epi16,
        _mm256_extracti128_si256, _mm256_madd_epi16, _mm256_setzero_si256,
    };

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn hsum256_i32(v: __m256i) -> i32 {
        let sum128 = _mm_add_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
        let sum64 = _mm_add_epi32(sum128, _mm_unpackhi_epi64(sum128, sum128));
        let sum32 = _mm_add_epi32(sum64, _mm_shuffle_epi32::<0x01>(sum64));
        _mm_cvtsi128_si32(sum32)
    }

    let rows = scales.len().min(out.len()).min(valid.len());
    if rows == 0 {
        return;
    }
    assert_eq!(qi.len(), dim);
    assert!(rows.checked_mul(dim).is_some_and(|need| q.len() >= need));

    let q_ptr = q.as_ptr();
    let qi_ptr = qi.as_ptr();
    let mut r = 0usize;

    while r + 4 <= rows {
        if valid[r] && valid[r + 1] && valid[r + 2] && valid[r + 3] {
            // SAFETY: `r + 4 <= rows` and `q.len() >= rows * dim`, so all four row pointers have `dim` readable bytes.
            let (p0, p1, p2, p3) = unsafe {
                (
                    q_ptr.add(r * dim),
                    q_ptr.add((r + 1) * dim),
                    q_ptr.add((r + 2) * dim),
                    q_ptr.add((r + 3) * dim),
                )
            };
            let mut acc0 = _mm256_setzero_si256();
            let mut acc1 = _mm256_setzero_si256();
            let mut acc2 = _mm256_setzero_si256();
            let mut acc3 = _mm256_setzero_si256();
            let mut i = 0usize;

            while i + 16 <= dim {
                // SAFETY: `i + 16 <= dim` ensures 16 bytes are in-bounds for `qi` and all four rows.
                let (vb, va0, va1, va2, va3) = unsafe {
                    (
                        _mm_loadu_si128(qi_ptr.add(i) as *const __m128i),
                        _mm_loadu_si128(p0.add(i) as *const __m128i),
                        _mm_loadu_si128(p1.add(i) as *const __m128i),
                        _mm_loadu_si128(p2.add(i) as *const __m128i),
                        _mm_loadu_si128(p3.add(i) as *const __m128i),
                    )
                };
                let vb16 = _mm256_cvtepi8_epi16(vb);
                acc0 = _mm256_add_epi32(acc0, _mm256_madd_epi16(_mm256_cvtepi8_epi16(va0), vb16));
                acc1 = _mm256_add_epi32(acc1, _mm256_madd_epi16(_mm256_cvtepi8_epi16(va1), vb16));
                acc2 = _mm256_add_epi32(acc2, _mm256_madd_epi16(_mm256_cvtepi8_epi16(va2), vb16));
                acc3 = _mm256_add_epi32(acc3, _mm256_madd_epi16(_mm256_cvtepi8_epi16(va3), vb16));
                i += 16;
            }

            // SAFETY: called inside `#[target_feature(enable = "avx2")]` function.
            let (mut d0, mut d1, mut d2, mut d3) = unsafe {
                (
                    hsum256_i32(acc0),
                    hsum256_i32(acc1),
                    hsum256_i32(acc2),
                    hsum256_i32(acc3),
                )
            };
            while i < dim {
                // SAFETY: `i < dim`, so all four row offsets and `qi_ptr.add(i)` are in-bounds.
                let b = unsafe { *qi_ptr.add(i) as i32 };
                // SAFETY: `i < dim`, in-bounds for `p0..p3`.
                unsafe {
                    d0 += (*p0.add(i) as i32) * b;
                    d1 += (*p1.add(i) as i32) * b;
                    d2 += (*p2.add(i) as i32) * b;
                    d3 += (*p3.add(i) as i32) * b;
                }
                i += 1;
            }
            out[r] = (d0 as f32) * (scales[r] * q_scale);
            out[r + 1] = (d1 as f32) * (scales[r + 1] * q_scale);
            out[r + 2] = (d2 as f32) * (scales[r + 2] * q_scale);
            out[r + 3] = (d3 as f32) * (scales[r + 3] * q_scale);
            r += 4;
            continue;
        }

        let end = r + 4;
        while r < end {
            if valid[r] {
                // SAFETY: `r < rows` and `q.len() >= rows * dim`.
                let p = unsafe { q_ptr.add(r * dim) };
                let mut acc0 = _mm256_setzero_si256();
                let mut acc1 = _mm256_setzero_si256();
                let mut i = 0usize;
                while i + 32 <= dim {
                    // SAFETY: `i + 32 <= dim` ensures 32 bytes are in-bounds.
                    let (va0, vb0, va1, vb1) = unsafe {
                        (
                            _mm_loadu_si128(p.add(i) as *const __m128i),
                            _mm_loadu_si128(qi_ptr.add(i) as *const __m128i),
                            _mm_loadu_si128(p.add(i + 16) as *const __m128i),
                            _mm_loadu_si128(qi_ptr.add(i + 16) as *const __m128i),
                        )
                    };
                    acc0 = _mm256_add_epi32(
                        acc0,
                        _mm256_madd_epi16(_mm256_cvtepi8_epi16(va0), _mm256_cvtepi8_epi16(vb0)),
                    );
                    acc1 = _mm256_add_epi32(
                        acc1,
                        _mm256_madd_epi16(_mm256_cvtepi8_epi16(va1), _mm256_cvtepi8_epi16(vb1)),
                    );
                    i += 32;
                }
                let mut acc = _mm256_add_epi32(acc0, acc1);
                while i + 16 <= dim {
                    // SAFETY: `i + 16 <= dim` ensures 16 bytes are in-bounds.
                    let (va, vb) = unsafe {
                        (
                            _mm_loadu_si128(p.add(i) as *const __m128i),
                            _mm_loadu_si128(qi_ptr.add(i) as *const __m128i),
                        )
                    };
                    acc = _mm256_add_epi32(
                        acc,
                        _mm256_madd_epi16(_mm256_cvtepi8_epi16(va), _mm256_cvtepi8_epi16(vb)),
                    );
                    i += 16;
                }
                // SAFETY: called inside `#[target_feature(enable = "avx2")]` function.
                let mut d = unsafe { hsum256_i32(acc) };
                while i < dim {
                    // SAFETY: `i < dim`.
                    d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                    i += 1;
                }
                out[r] = (d as f32) * (scales[r] * q_scale);
            }
            r += 1;
        }
    }

    while r < rows {
        if valid[r] {
            // SAFETY: `r < rows` and `q.len() >= rows * dim`.
            let p = unsafe { q_ptr.add(r * dim) };
            let mut acc0 = _mm256_setzero_si256();
            let mut acc1 = _mm256_setzero_si256();
            let mut i = 0usize;
            while i + 32 <= dim {
                // SAFETY: `i + 32 <= dim` ensures 32 bytes are in-bounds.
                let (va0, vb0, va1, vb1) = unsafe {
                    (
                        _mm_loadu_si128(p.add(i) as *const __m128i),
                        _mm_loadu_si128(qi_ptr.add(i) as *const __m128i),
                        _mm_loadu_si128(p.add(i + 16) as *const __m128i),
                        _mm_loadu_si128(qi_ptr.add(i + 16) as *const __m128i),
                    )
                };
                acc0 = _mm256_add_epi32(
                    acc0,
                    _mm256_madd_epi16(_mm256_cvtepi8_epi16(va0), _mm256_cvtepi8_epi16(vb0)),
                );
                acc1 = _mm256_add_epi32(
                    acc1,
                    _mm256_madd_epi16(_mm256_cvtepi8_epi16(va1), _mm256_cvtepi8_epi16(vb1)),
                );
                i += 32;
            }
            let mut acc = _mm256_add_epi32(acc0, acc1);
            while i + 16 <= dim {
                // SAFETY: `i + 16 <= dim` ensures 16 bytes are in-bounds.
                let (va, vb) = unsafe {
                    (
                        _mm_loadu_si128(p.add(i) as *const __m128i),
                        _mm_loadu_si128(qi_ptr.add(i) as *const __m128i),
                    )
                };
                acc = _mm256_add_epi32(
                    acc,
                    _mm256_madd_epi16(_mm256_cvtepi8_epi16(va), _mm256_cvtepi8_epi16(vb)),
                );
                i += 16;
            }
            // SAFETY: called inside `#[target_feature(enable = "avx2")]` function.
            let mut d = unsafe { hsum256_i32(acc) };
            while i < dim {
                // SAFETY: `i < dim`.
                d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                i += 1;
            }
            out[r] = (d as f32) * (scales[r] * q_scale);
        }
        r += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,avxvnni")]
unsafe fn score_contiguous_rows_vnni(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    use std::arch::x86_64::{
        __m256i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm_unpackhi_epi64,
        _mm256_add_epi32, _mm256_castsi256_si128, _mm256_dpbusd_avx_epi32,
        _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_set1_epi8, _mm256_setzero_si256,
        _mm256_xor_si256,
    };

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn hsum256_i32(v: __m256i) -> i32 {
        let sum128 = _mm_add_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
        let sum64 = _mm_add_epi32(sum128, _mm_unpackhi_epi64(sum128, sum128));
        let sum32 = _mm_add_epi32(sum64, _mm_shuffle_epi32::<0x01>(sum64));
        _mm_cvtsi128_si32(sum32)
    }

    let rows = scales.len().min(out.len()).min(valid.len());
    if rows == 0 {
        return;
    }
    assert_eq!(qi.len(), dim);
    assert!(rows.checked_mul(dim).is_some_and(|need| q.len() >= need));

    let q_ptr = q.as_ptr();
    let qi_ptr = qi.as_ptr();
    let bias = _mm256_set1_epi8(i8::MIN);
    let sum_qi_bias = sum_i8_simd_prefix(qi).wrapping_shl(7);
    let mut r = 0usize;

    while r + 4 <= rows {
        if valid[r] && valid[r + 1] && valid[r + 2] && valid[r + 3] {
            // SAFETY: `r + 4 <= rows` and `q.len() >= rows * dim`, so all four rows have `dim` bytes.
            let (p0, p1, p2, p3) = unsafe {
                (
                    q_ptr.add(r * dim),
                    q_ptr.add((r + 1) * dim),
                    q_ptr.add((r + 2) * dim),
                    q_ptr.add((r + 3) * dim),
                )
            };
            let mut dot0 = _mm256_setzero_si256();
            let mut dot1 = _mm256_setzero_si256();
            let mut dot2 = _mm256_setzero_si256();
            let mut dot3 = _mm256_setzero_si256();
            let mut i = 0usize;

            while i + 32 <= dim {
                // SAFETY: `i + 32 <= dim` ensures 32 bytes are in-bounds for `qi` and all four rows.
                let (vb, va0, va1, va2, va3) = unsafe {
                    (
                        _mm256_loadu_si256(qi_ptr.add(i) as *const __m256i),
                        _mm256_loadu_si256(p0.add(i) as *const __m256i),
                        _mm256_loadu_si256(p1.add(i) as *const __m256i),
                        _mm256_loadu_si256(p2.add(i) as *const __m256i),
                        _mm256_loadu_si256(p3.add(i) as *const __m256i),
                    )
                };
                dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va0, bias), vb);
                dot1 = _mm256_dpbusd_avx_epi32(dot1, _mm256_xor_si256(va1, bias), vb);
                dot2 = _mm256_dpbusd_avx_epi32(dot2, _mm256_xor_si256(va2, bias), vb);
                dot3 = _mm256_dpbusd_avx_epi32(dot3, _mm256_xor_si256(va3, bias), vb);
                i += 32;
            }

            // SAFETY: called inside `#[target_feature(enable = "avx2,avxvnni")]` function.
            let (mut d0, mut d1, mut d2, mut d3) = unsafe {
                (
                    hsum256_i32(dot0).wrapping_sub(sum_qi_bias),
                    hsum256_i32(dot1).wrapping_sub(sum_qi_bias),
                    hsum256_i32(dot2).wrapping_sub(sum_qi_bias),
                    hsum256_i32(dot3).wrapping_sub(sum_qi_bias),
                )
            };
            while i < dim {
                // SAFETY: `i < dim`.
                let b = unsafe { *qi_ptr.add(i) as i32 };
                // SAFETY: `i < dim`, in-bounds for `p0..p3`.
                unsafe {
                    d0 += (*p0.add(i) as i32) * b;
                    d1 += (*p1.add(i) as i32) * b;
                    d2 += (*p2.add(i) as i32) * b;
                    d3 += (*p3.add(i) as i32) * b;
                }
                i += 1;
            }
            out[r] = (d0 as f32) * (scales[r] * q_scale);
            out[r + 1] = (d1 as f32) * (scales[r + 1] * q_scale);
            out[r + 2] = (d2 as f32) * (scales[r + 2] * q_scale);
            out[r + 3] = (d3 as f32) * (scales[r + 3] * q_scale);
            r += 4;
            continue;
        }

        let end = r + 4;
        while r < end {
            if valid[r] {
                // SAFETY: `r < rows` and `q.len() >= rows * dim`.
                let p = unsafe { q_ptr.add(r * dim) };
                let mut dot0 = _mm256_setzero_si256();
                let mut dot1 = _mm256_setzero_si256();
                let mut i = 0usize;
                while i + 64 <= dim {
                    // SAFETY: `i + 64 <= dim` ensures 64 bytes are in-bounds.
                    let (va0, vb0, va1, vb1) = unsafe {
                        (
                            _mm256_loadu_si256(p.add(i) as *const __m256i),
                            _mm256_loadu_si256(qi_ptr.add(i) as *const __m256i),
                            _mm256_loadu_si256(p.add(i + 32) as *const __m256i),
                            _mm256_loadu_si256(qi_ptr.add(i + 32) as *const __m256i),
                        )
                    };
                    dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va0, bias), vb0);
                    dot1 = _mm256_dpbusd_avx_epi32(dot1, _mm256_xor_si256(va1, bias), vb1);
                    i += 64;
                }
                while i + 32 <= dim {
                    // SAFETY: `i + 32 <= dim` ensures 32 bytes are in-bounds.
                    let (va, vb) = unsafe {
                        (
                            _mm256_loadu_si256(p.add(i) as *const __m256i),
                            _mm256_loadu_si256(qi_ptr.add(i) as *const __m256i),
                        )
                    };
                    dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va, bias), vb);
                    i += 32;
                }
                // SAFETY: called inside `#[target_feature(enable = "avx2,avxvnni")]` function.
                let mut d =
                    unsafe { hsum256_i32(_mm256_add_epi32(dot0, dot1)) }.wrapping_sub(sum_qi_bias);
                while i < dim {
                    // SAFETY: `i < dim`.
                    d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                    i += 1;
                }
                out[r] = (d as f32) * (scales[r] * q_scale);
            }
            r += 1;
        }
    }

    while r < rows {
        if valid[r] {
            // SAFETY: `r < rows` and `q.len() >= rows * dim`.
            let p = unsafe { q_ptr.add(r * dim) };
            let mut dot0 = _mm256_setzero_si256();
            let mut dot1 = _mm256_setzero_si256();
            let mut i = 0usize;
            while i + 64 <= dim {
                // SAFETY: `i + 64 <= dim` ensures 64 bytes are in-bounds.
                let (va0, vb0, va1, vb1) = unsafe {
                    (
                        _mm256_loadu_si256(p.add(i) as *const __m256i),
                        _mm256_loadu_si256(qi_ptr.add(i) as *const __m256i),
                        _mm256_loadu_si256(p.add(i + 32) as *const __m256i),
                        _mm256_loadu_si256(qi_ptr.add(i + 32) as *const __m256i),
                    )
                };
                dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va0, bias), vb0);
                dot1 = _mm256_dpbusd_avx_epi32(dot1, _mm256_xor_si256(va1, bias), vb1);
                i += 64;
            }
            while i + 32 <= dim {
                // SAFETY: `i + 32 <= dim` ensures 32 bytes are in-bounds.
                let (va, vb) = unsafe {
                    (
                        _mm256_loadu_si256(p.add(i) as *const __m256i),
                        _mm256_loadu_si256(qi_ptr.add(i) as *const __m256i),
                    )
                };
                dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va, bias), vb);
                i += 32;
            }
            // SAFETY: called inside `#[target_feature(enable = "avx2,avxvnni")]` function.
            let mut d =
                unsafe { hsum256_i32(_mm256_add_epi32(dot0, dot1)) }.wrapping_sub(sum_qi_bias);
            while i < dim {
                // SAFETY: `i < dim`.
                d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                i += 1;
            }
            out[r] = (d as f32) * (scales[r] * q_scale);
        }
        r += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]
unsafe fn score_contiguous_rows_avx512vnni(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    use std::arch::x86_64::{
        __m256i, __m512i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm_unpackhi_epi64,
        _mm256_add_epi32, _mm256_castsi256_si128, _mm256_dpbusd_epi32, _mm256_extracti128_si256,
        _mm256_loadu_si256, _mm256_xor_si256, _mm512_add_epi32, _mm512_castsi512_si256,
        _mm512_dpbusd_epi32, _mm512_extracti64x4_epi64, _mm512_loadu_si512, _mm512_set1_epi8,
        _mm512_setzero_si512, _mm512_xor_si512,
    };

    #[target_feature(enable = "avx512f")]
    #[inline]
    unsafe fn fold512_to_256(v: __m512i) -> __m256i {
        _mm256_add_epi32(_mm512_castsi512_si256(v), _mm512_extracti64x4_epi64::<1>(v))
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn hsum256_i32(v: __m256i) -> i32 {
        let sum128 = _mm_add_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
        let sum64 = _mm_add_epi32(sum128, _mm_unpackhi_epi64(sum128, sum128));
        let sum32 = _mm_add_epi32(sum64, _mm_shuffle_epi32::<0x01>(sum64));
        _mm_cvtsi128_si32(sum32)
    }

    let rows = scales.len().min(out.len()).min(valid.len());
    if rows == 0 {
        return;
    }
    assert_eq!(qi.len(), dim);
    assert!(rows.checked_mul(dim).is_some_and(|need| q.len() >= need));

    let q_ptr = q.as_ptr();
    let qi_ptr = qi.as_ptr();
    let bias512 = _mm512_set1_epi8(i8::MIN);
    let bias256 = _mm512_castsi512_si256(bias512);
    let sum_qi_bias = sum_i8_simd_prefix(qi).wrapping_shl(7);
    let mut r = 0usize;

    while r + 4 <= rows {
        if valid[r] && valid[r + 1] && valid[r + 2] && valid[r + 3] {
            // SAFETY: `r + 4 <= rows` and `q.len() >= rows * dim`, so all four rows have `dim` bytes.
            let (p0, p1, p2, p3) = unsafe {
                (
                    q_ptr.add(r * dim),
                    q_ptr.add((r + 1) * dim),
                    q_ptr.add((r + 2) * dim),
                    q_ptr.add((r + 3) * dim),
                )
            };
            let mut dot0 = _mm512_setzero_si512();
            let mut dot1 = _mm512_setzero_si512();
            let mut dot2 = _mm512_setzero_si512();
            let mut dot3 = _mm512_setzero_si512();
            let mut i = 0usize;

            while i + 64 <= dim {
                // SAFETY: `i + 64 <= dim` ensures 64 bytes are in-bounds for `qi` and all four rows.
                let (vb, va0, va1, va2, va3) = unsafe {
                    (
                        _mm512_loadu_si512(qi_ptr.add(i).cast()),
                        _mm512_loadu_si512(p0.add(i).cast()),
                        _mm512_loadu_si512(p1.add(i).cast()),
                        _mm512_loadu_si512(p2.add(i).cast()),
                        _mm512_loadu_si512(p3.add(i).cast()),
                    )
                };
                dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va0, bias512), vb);
                dot1 = _mm512_dpbusd_epi32(dot1, _mm512_xor_si512(va1, bias512), vb);
                dot2 = _mm512_dpbusd_epi32(dot2, _mm512_xor_si512(va2, bias512), vb);
                dot3 = _mm512_dpbusd_epi32(dot3, _mm512_xor_si512(va3, bias512), vb);
                i += 64;
            }

            // SAFETY: called inside `#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]` function.
            let (mut d256_0, mut d256_1, mut d256_2, mut d256_3) = unsafe {
                (
                    fold512_to_256(dot0),
                    fold512_to_256(dot1),
                    fold512_to_256(dot2),
                    fold512_to_256(dot3),
                )
            };
            if i + 32 <= dim {
                // SAFETY: `i + 32 <= dim` ensures 32 bytes are in-bounds for `qi` and all four rows.
                let (vb, va0, va1, va2, va3) = unsafe {
                    (
                        _mm256_loadu_si256(qi_ptr.add(i) as *const __m256i),
                        _mm256_loadu_si256(p0.add(i) as *const __m256i),
                        _mm256_loadu_si256(p1.add(i) as *const __m256i),
                        _mm256_loadu_si256(p2.add(i) as *const __m256i),
                        _mm256_loadu_si256(p3.add(i) as *const __m256i),
                    )
                };
                d256_0 = _mm256_dpbusd_epi32(d256_0, _mm256_xor_si256(va0, bias256), vb);
                d256_1 = _mm256_dpbusd_epi32(d256_1, _mm256_xor_si256(va1, bias256), vb);
                d256_2 = _mm256_dpbusd_epi32(d256_2, _mm256_xor_si256(va2, bias256), vb);
                d256_3 = _mm256_dpbusd_epi32(d256_3, _mm256_xor_si256(va3, bias256), vb);
                i += 32;
            }

            // SAFETY: called inside `#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]` function.
            let (mut d0, mut d1, mut d2, mut d3) = unsafe {
                (
                    hsum256_i32(d256_0).wrapping_sub(sum_qi_bias),
                    hsum256_i32(d256_1).wrapping_sub(sum_qi_bias),
                    hsum256_i32(d256_2).wrapping_sub(sum_qi_bias),
                    hsum256_i32(d256_3).wrapping_sub(sum_qi_bias),
                )
            };
            while i < dim {
                // SAFETY: `i < dim`.
                let b = unsafe { *qi_ptr.add(i) as i32 };
                // SAFETY: `i < dim`, in-bounds for `p0..p3`.
                unsafe {
                    d0 += (*p0.add(i) as i32) * b;
                    d1 += (*p1.add(i) as i32) * b;
                    d2 += (*p2.add(i) as i32) * b;
                    d3 += (*p3.add(i) as i32) * b;
                }
                i += 1;
            }
            out[r] = (d0 as f32) * (scales[r] * q_scale);
            out[r + 1] = (d1 as f32) * (scales[r + 1] * q_scale);
            out[r + 2] = (d2 as f32) * (scales[r + 2] * q_scale);
            out[r + 3] = (d3 as f32) * (scales[r + 3] * q_scale);
            r += 4;
            continue;
        }

        let end = r + 4;
        while r < end {
            if valid[r] {
                // SAFETY: `r < rows` and `q.len() >= rows * dim`.
                let p = unsafe { q_ptr.add(r * dim) };
                let mut dot0 = _mm512_setzero_si512();
                let mut dot1 = _mm512_setzero_si512();
                let mut i = 0usize;
                while i + 128 <= dim {
                    // SAFETY: `i + 128 <= dim` ensures 128 bytes are in-bounds.
                    let (va0, vb0, va1, vb1) = unsafe {
                        (
                            _mm512_loadu_si512(p.add(i).cast()),
                            _mm512_loadu_si512(qi_ptr.add(i).cast()),
                            _mm512_loadu_si512(p.add(i + 64).cast()),
                            _mm512_loadu_si512(qi_ptr.add(i + 64).cast()),
                        )
                    };
                    dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va0, bias512), vb0);
                    dot1 = _mm512_dpbusd_epi32(dot1, _mm512_xor_si512(va1, bias512), vb1);
                    i += 128;
                }
                while i + 64 <= dim {
                    // SAFETY: `i + 64 <= dim` ensures 64 bytes are in-bounds.
                    let (va, vb) = unsafe {
                        (
                            _mm512_loadu_si512(p.add(i).cast()),
                            _mm512_loadu_si512(qi_ptr.add(i).cast()),
                        )
                    };
                    dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va, bias512), vb);
                    i += 64;
                }
                // SAFETY: called inside `#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]` function.
                let mut d256 = unsafe { fold512_to_256(_mm512_add_epi32(dot0, dot1)) };
                if i + 32 <= dim {
                    // SAFETY: `i + 32 <= dim` ensures 32 bytes are in-bounds.
                    let (va, vb) = unsafe {
                        (
                            _mm256_loadu_si256(p.add(i) as *const __m256i),
                            _mm256_loadu_si256(qi_ptr.add(i) as *const __m256i),
                        )
                    };
                    d256 = _mm256_dpbusd_epi32(d256, _mm256_xor_si256(va, bias256), vb);
                    i += 32;
                }
                // SAFETY: called inside `#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]` function.
                let mut d = unsafe { hsum256_i32(d256) }.wrapping_sub(sum_qi_bias);
                while i < dim {
                    // SAFETY: `i < dim`.
                    d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                    i += 1;
                }
                out[r] = (d as f32) * (scales[r] * q_scale);
            }
            r += 1;
        }
    }

    while r < rows {
        if valid[r] {
            // SAFETY: `r < rows` and `q.len() >= rows * dim`.
            let p = unsafe { q_ptr.add(r * dim) };
            let mut dot0 = _mm512_setzero_si512();
            let mut dot1 = _mm512_setzero_si512();
            let mut i = 0usize;
            while i + 128 <= dim {
                // SAFETY: `i + 128 <= dim` ensures 128 bytes are in-bounds.
                let (va0, vb0, va1, vb1) = unsafe {
                    (
                        _mm512_loadu_si512(p.add(i).cast()),
                        _mm512_loadu_si512(qi_ptr.add(i).cast()),
                        _mm512_loadu_si512(p.add(i + 64).cast()),
                        _mm512_loadu_si512(qi_ptr.add(i + 64).cast()),
                    )
                };
                dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va0, bias512), vb0);
                dot1 = _mm512_dpbusd_epi32(dot1, _mm512_xor_si512(va1, bias512), vb1);
                i += 128;
            }
            while i + 64 <= dim {
                // SAFETY: `i + 64 <= dim` ensures 64 bytes are in-bounds.
                let (va, vb) = unsafe {
                    (
                        _mm512_loadu_si512(p.add(i).cast()),
                        _mm512_loadu_si512(qi_ptr.add(i).cast()),
                    )
                };
                dot0 = _mm512_dpbusd_epi32(dot0, _mm512_xor_si512(va, bias512), vb);
                i += 64;
            }
            // SAFETY: called inside `#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]` function.
            let mut d256 = unsafe { fold512_to_256(_mm512_add_epi32(dot0, dot1)) };
            if i + 32 <= dim {
                // SAFETY: `i + 32 <= dim` ensures 32 bytes are in-bounds.
                let (va, vb) = unsafe {
                    (
                        _mm256_loadu_si256(p.add(i) as *const __m256i),
                        _mm256_loadu_si256(qi_ptr.add(i) as *const __m256i),
                    )
                };
                d256 = _mm256_dpbusd_epi32(d256, _mm256_xor_si256(va, bias256), vb);
                i += 32;
            }
            // SAFETY: called inside `#[target_feature(enable = "avx512vnni,avx512vl,avx512bw")]` function.
            let mut d = unsafe { hsum256_i32(d256) }.wrapping_sub(sum_qi_bias);
            while i < dim {
                // SAFETY: `i < dim`.
                d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                i += 1;
            }
            out[r] = (d as f32) * (scales[r] * q_scale);
        }
        r += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "dotprod")]
unsafe fn score_contiguous_rows_dotprod(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    use std::arch::aarch64::*;

    let rows = scales.len().min(out.len()).min(valid.len());
    if rows == 0 {
        return;
    }
    assert_eq!(qi.len(), dim);
    assert!(rows.checked_mul(dim).is_some_and(|need| q.len() >= need));

    let q_ptr = q.as_ptr();
    let qi_ptr = qi.as_ptr();
    let mut r = 0usize;

    while r + 4 <= rows {
        if valid[r] && valid[r + 1] && valid[r + 2] && valid[r + 3] {
            // SAFETY: `r + 4 <= rows` and `q.len() >= rows * dim`.
            let (p0, p1, p2, p3) = unsafe {
                (
                    q_ptr.add(r * dim),
                    q_ptr.add((r + 1) * dim),
                    q_ptr.add((r + 2) * dim),
                    q_ptr.add((r + 3) * dim),
                )
            };
            let mut acc0 = vdupq_n_s32(0);
            let mut acc1 = vdupq_n_s32(0);
            let mut acc2 = vdupq_n_s32(0);
            let mut acc3 = vdupq_n_s32(0);
            let mut i = 0usize;
            while i + 16 <= dim {
                // SAFETY: `i + 16 <= dim` ensures 16 bytes are in-bounds for `qi` and all four rows.
                let (vb, va0, va1, va2, va3) = unsafe {
                    (
                        vld1q_s8(qi_ptr.add(i)),
                        vld1q_s8(p0.add(i)),
                        vld1q_s8(p1.add(i)),
                        vld1q_s8(p2.add(i)),
                        vld1q_s8(p3.add(i)),
                    )
                };
                acc0 = vdotq_s32(acc0, va0, vb);
                acc1 = vdotq_s32(acc1, va1, vb);
                acc2 = vdotq_s32(acc2, va2, vb);
                acc3 = vdotq_s32(acc3, va3, vb);
                i += 16;
            }
            let mut d0 = vaddvq_s32(acc0);
            let mut d1 = vaddvq_s32(acc1);
            let mut d2 = vaddvq_s32(acc2);
            let mut d3 = vaddvq_s32(acc3);
            while i < dim {
                // SAFETY: `i < dim`.
                let b = unsafe { *qi_ptr.add(i) as i32 };
                // SAFETY: `i < dim`, in-bounds for `p0..p3`.
                unsafe {
                    d0 += (*p0.add(i) as i32) * b;
                    d1 += (*p1.add(i) as i32) * b;
                    d2 += (*p2.add(i) as i32) * b;
                    d3 += (*p3.add(i) as i32) * b;
                }
                i += 1;
            }
            out[r] = (d0 as f32) * (scales[r] * q_scale);
            out[r + 1] = (d1 as f32) * (scales[r + 1] * q_scale);
            out[r + 2] = (d2 as f32) * (scales[r + 2] * q_scale);
            out[r + 3] = (d3 as f32) * (scales[r + 3] * q_scale);
            r += 4;
            continue;
        }
        let end = r + 4;
        while r < end {
            if valid[r] {
                // SAFETY: `r < rows` and `q.len() >= rows * dim`.
                let p = unsafe { q_ptr.add(r * dim) };
                let mut acc = vdupq_n_s32(0);
                let mut i = 0usize;
                while i + 16 <= dim {
                    // SAFETY: `i + 16 <= dim`.
                    let (va, vb) = unsafe { (vld1q_s8(p.add(i)), vld1q_s8(qi_ptr.add(i))) };
                    acc = vdotq_s32(acc, va, vb);
                    i += 16;
                }
                let mut d = vaddvq_s32(acc);
                while i < dim {
                    // SAFETY: `i < dim`.
                    d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                    i += 1;
                }
                out[r] = (d as f32) * (scales[r] * q_scale);
            }
            r += 1;
        }
    }

    while r < rows {
        if valid[r] {
            // SAFETY: `r < rows` and `q.len() >= rows * dim`.
            let p = unsafe { q_ptr.add(r * dim) };
            let mut acc = vdupq_n_s32(0);
            let mut i = 0usize;
            while i + 16 <= dim {
                // SAFETY: `i + 16 <= dim`.
                let (va, vb) = unsafe { (vld1q_s8(p.add(i)), vld1q_s8(qi_ptr.add(i))) };
                acc = vdotq_s32(acc, va, vb);
                i += 16;
            }
            let mut d = vaddvq_s32(acc);
            while i < dim {
                // SAFETY: `i < dim`.
                d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                i += 1;
            }
            out[r] = (d as f32) * (scales[r] * q_scale);
        }
        r += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn score_contiguous_rows_neon(
    q: &[i8],
    dim: usize,
    scales: &[f32],
    qi: &[i8],
    q_scale: f32,
    out: &mut [f32],
    valid: &[bool],
) {
    use std::arch::aarch64::*;

    let rows = scales.len().min(out.len()).min(valid.len());
    if rows == 0 {
        return;
    }
    assert_eq!(qi.len(), dim);
    assert!(rows.checked_mul(dim).is_some_and(|need| q.len() >= need));

    let q_ptr = q.as_ptr();
    let qi_ptr = qi.as_ptr();
    let mut r = 0usize;

    while r < rows {
        if valid[r] {
            // SAFETY: `r < rows` and `q.len() >= rows * dim`.
            let p = unsafe { q_ptr.add(r * dim) };
            let mut acc0 = vdupq_n_s32(0);
            let mut acc1 = vdupq_n_s32(0);
            let mut i = 0usize;
            while i + 32 <= dim {
                // SAFETY: `i + 32 <= dim`.
                let (va0, vb0, va1, vb1) = unsafe {
                    (
                        vld1q_s8(p.add(i)),
                        vld1q_s8(qi_ptr.add(i)),
                        vld1q_s8(p.add(i + 16)),
                        vld1q_s8(qi_ptr.add(i + 16)),
                    )
                };
                acc0 = vpadalq_s16(acc0, vmull_s8(vget_low_s8(va0), vget_low_s8(vb0)));
                acc0 = vpadalq_s16(acc0, vmull_s8(vget_high_s8(va0), vget_high_s8(vb0)));
                acc1 = vpadalq_s16(acc1, vmull_s8(vget_low_s8(va1), vget_low_s8(vb1)));
                acc1 = vpadalq_s16(acc1, vmull_s8(vget_high_s8(va1), vget_high_s8(vb1)));
                i += 32;
            }
            let mut acc = vaddq_s32(acc0, acc1);
            while i + 16 <= dim {
                // SAFETY: `i + 16 <= dim`.
                let (va, vb) = unsafe { (vld1q_s8(p.add(i)), vld1q_s8(qi_ptr.add(i))) };
                acc = vpadalq_s16(acc, vmull_s8(vget_low_s8(va), vget_low_s8(vb)));
                acc = vpadalq_s16(acc, vmull_s8(vget_high_s8(va), vget_high_s8(vb)));
                i += 16;
            }
            let mut d = vaddvq_s32(acc);
            while i < dim {
                // SAFETY: `i < dim`.
                d += unsafe { (*p.add(i) as i32) * (*qi_ptr.add(i) as i32) };
                i += 1;
            }
            out[r] = (d as f32) * (scales[r] * q_scale);
        }
        r += 1;
    }
}

/// The shortlist vector lookup: parameters are `model`, `kind`, and a JSON array of ids.
pub(super) fn prepare_shortlist(c: &Connection) -> Result<rusqlite::CachedStatement<'_>> {
    Ok(c.prepare_cached(
        "SELECT id,signature,vector FROM embeddings WHERE model=?1 AND kind=?2 AND id IN (SELECT value FROM json_each(?3))",
    )?)
}

/// The blended dense score of every entry that has a current vector in every model: per model the cosines are z-scored over those
/// entries, then averaged. `z` is NaN where an entry has no usable vector (missing from a model, other signature, filtered out).
/// Keys are sorted, so a lookup is a binary search and a query never builds a hash map over the corpus.
pub(super) enum DenseMeta {
    Matrix(Arc<Matrix>),
    /// Some rows of the first model's matrix, which holds their signatures.
    Rows(Box<RowsMeta>),
    Fetched(Box<FetchedMeta>),
    Owned(Box<OwnedMeta>),
}
/// Selected keys (sorted) and the row each one has in `matrix`.
pub(super) struct RowsMeta {
    matrix: Arc<Matrix>,
    keys: Vec<(u8, i64)>,
    rows: Vec<usize>,
}
/// Keys (sorted) and the signature each one had in the first model, as a byte range of `text` (empty when unmatched).
/// One buffer instead of one allocation per fetched row; SQLite returns the rows in any order, hence ranges.
pub(super) struct FetchedMeta {
    keys: Vec<(u8, i64)>,
    text: String,
    spans: Vec<(usize, usize)>,
}
/// Keys (sorted) with one owned signature each.
pub(super) struct OwnedMeta {
    pub(super) keys: Vec<(u8, i64)>,
    pub(super) sigs: Vec<Box<str>>,
}
impl DenseMeta {
    pub(super) fn keys(&self) -> &[(u8, i64)] {
        match self {
            DenseMeta::Matrix(m) => &m.keys,
            DenseMeta::Rows(r) => &r.keys,
            DenseMeta::Fetched(f) => &f.keys,
            DenseMeta::Owned(o) => &o.keys,
        }
    }
    pub(super) fn sig(&self, i: usize) -> &str {
        match self {
            DenseMeta::Matrix(m) => &m.sigs[i],
            DenseMeta::Rows(r) => &r.matrix.sigs[r.rows[i]],
            DenseMeta::Fetched(f) => &f.text[f.spans[i].0..f.spans[i].1],
            DenseMeta::Owned(o) => &o.sigs[i],
        }
    }
}

fn equal_weights(models: usize) -> Vec<f64> {
    vec![1.0 / models.max(1) as f64; models]
}

/// Find `key` in the strictly ascending `keys` from `cur` on, for keys looked up in ascending order: a few linear steps
/// (dense selections), then a binary search of the rest (gaps). `cur` ends just past the match, or where `key` would be.
#[inline]
pub(super) fn seek_sorted_key(
    keys: &[(u8, i64)],
    cur: &mut usize,
    key: (u8, i64),
) -> Option<usize> {
    let tail = keys.get(*cur..)?;
    const LINEAR_LIMIT: usize = 8;
    let probe_end = tail.len().min(LINEAR_LIMIT);
    for (offset, &k) in tail[..probe_end].iter().enumerate() {
        match k.cmp(&key) {
            std::cmp::Ordering::Less => continue,
            std::cmp::Ordering::Equal => {
                let idx = *cur + offset;
                *cur = idx + 1;
                return Some(idx);
            }
            std::cmp::Ordering::Greater => {
                *cur += offset;
                return None;
            }
        }
    }
    *cur += probe_end;
    match keys[*cur..].binary_search(&key) {
        Ok(offset) => {
            let idx = *cur + offset;
            *cur = idx + 1;
            Some(idx)
        }
        Err(offset) => {
            *cur += offset;
            None
        }
    }
}

pub(super) struct Dense {
    pub(super) meta: DenseMeta,
    pub(super) z: Vec<f32>,
    /// Mean raw cosine similarity across models (NaN when invalid), used for optional relevance floors (#356).
    pub(super) cos: Vec<f32>,
}
impl Dense {
    #[allow(dead_code)]
    pub(super) fn blend(meta: DenseMeta, cos: Vec<Vec<f32>>) -> Dense {
        let equal = equal_weights(cos.len());
        Self::blend_weighted(meta, cos, &equal)
    }

    /// Blend per-model cosines using `z_weights` for standardized ranking while keeping `Dense::cos`
    /// as the unweighted cross-model mean so configured cosine floors stay calibrated (#398).
    pub(super) fn blend_weighted(meta: DenseMeta, cos: Vec<Vec<f32>>, z_weights: &[f64]) -> Dense {
        Self::blend_masked(meta, cos, z_weights, |_| true)
    }

    /// [`Self::blend_weighted`] over the rows `ok` keeps. The others get no score and count in no model's mean or
    /// deviation, whatever cosine a model scored before a later one ruled the row out.
    fn blend_rows(meta: DenseMeta, cos: Vec<Vec<f32>>, z_weights: &[f64], ok: &[bool]) -> Dense {
        Self::blend_masked(meta, cos, z_weights, |i| ok[i])
    }

    /// Row by row, so the `f64` sums need no per-row scratch: `z` is the only new buffer and the mean cosines overwrite
    /// the first model's. Per row the terms are added in model order, which keeps the result bit-exact.
    fn blend_masked(
        meta: DenseMeta,
        mut cos: Vec<Vec<f32>>,
        z_weights: &[f64],
        ok: impl Fn(usize) -> bool,
    ) -> Dense {
        struct ModelStats {
            mean: f64,
            sd: f64,
            weight: f64,
        }
        let len = meta.keys().len();
        let inv_models = 1.0 / cos.len().max(1) as f64;
        let stats: Vec<ModelStats> = cos
            .iter()
            .enumerate()
            .map(|(mi, per_model)| {
                debug_assert_eq!(per_model.len(), len);
                let weight = z_weights.get(mi).copied().unwrap_or(inv_models);
                if weight == 0.0 {
                    let (mean, sd) = (0.0, 1.0);
                    return ModelStats { mean, sd, weight };
                }
                let (mut count, mut sum) = (0usize, 0.0f64);
                for (i, &c) in per_model.iter().enumerate() {
                    if c.is_finite() && ok(i) {
                        count += 1;
                        sum += c as f64;
                    }
                }
                let n = count.max(1) as f64;
                let mean = sum / n;
                let mut var_sum = 0.0f64;
                for (i, &c) in per_model.iter().enumerate() {
                    if c.is_finite() && ok(i) {
                        let d = c as f64 - mean;
                        var_sum += d * d;
                    }
                }
                let var = var_sum / n;
                let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
                ModelStats { mean, sd, weight }
            })
            .collect();
        let Some((first, rest)) = cos.split_first_mut() else {
            return Dense {
                meta,
                z: vec![0.0; len],
                cos: vec![0.0; len],
            };
        };
        let mut z = Vec::with_capacity(len);
        for (i, first_cos) in first.iter_mut().enumerate() {
            if !ok(i) {
                z.push(f32::NAN);
                *first_cos = f32::NAN;
                continue;
            }
            let (mut zi, mut ci) = (0.0f64, 0.0f64);
            let row = std::iter::once(*first_cos).chain(rest.iter().map(|m| m[i]));
            for (c, s) in row.zip(&stats) {
                if s.weight != 0.0 {
                    zi += (c as f64 - s.mean) / s.sd * s.weight; // NaN stays NaN
                } else if c.is_nan() {
                    zi = f64::NAN;
                }
                ci += c as f64 * inv_models; // NaN stays NaN
            }
            // An infinite cosine gets no score either: NaN is what every reader of `z` and `cos` skips.
            let finite = zi.is_finite() && ci.is_finite();
            z.push(if finite { zi as f32 } else { f32::NAN });
            *first_cos = if finite { ci as f32 } else { f32::NAN };
        }
        Dense {
            meta,
            z,
            cos: cos.swap_remove(0),
        }
    }
    /// Exact: score every stored vector of every model (eligible entries only).
    /// With `verified`, only entries that are live and whose vector matches their text are scored; the other models must then
    /// carry the same signature, so they match the text too.
    #[cfg(test)]
    pub(super) fn scan(
        mats: &[Arc<Matrix>],
        qvecs: &[impl AsRef<[f32]>],
        verified: Option<&Verified>,
        keep: impl Fn(u8, i64) -> bool,
    ) -> Dense {
        Self::scan_with_dot(mats, qvecs, verified, keep, dot_kernel())
    }

    pub(super) fn scan_weighted(
        mats: &[Arc<Matrix>],
        qvecs: &[impl AsRef<[f32]>],
        verified: Option<&Verified>,
        keep: impl Fn(u8, i64) -> bool,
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

    #[cfg(test)]
    pub(super) fn scan_with_dot(
        mats: &[Arc<Matrix>],
        qvecs: &[impl AsRef<[f32]>],
        verified: Option<&Verified>,
        keep: impl Fn(u8, i64) -> bool,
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

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn scan_with_options(
        mats: &[Arc<Matrix>],
        qvecs: &[impl AsRef<[f32]>],
        verified: Option<&Verified>,
        keep: impl Fn(u8, i64) -> bool,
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
        qvecs: &[impl AsRef<[f32]>],
        verified: Option<&Verified>,
        keep: impl Fn(u8, i64) -> bool,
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
            .map(|(i, (kind, id))| verified.is_none_or(|v| v.current[i]) && keep(*kind, *id))
            .collect();
        let requested_threads = if n >= parallel_threshold && max_threads > 1 {
            std::thread::available_parallelism()
                .map_or(1, |p| p.get())
                .min(max_threads)
                .min(n)
        } else {
            1
        };
        let use_default_kernel = std::ptr::fn_addr_eq(dot, dot_kernel())
            || std::ptr::fn_addr_eq(dot, dot_i8 as fn(&[i8], &[i8]) -> i32);
        let vnni_query_dot = if use_default_kernel {
            dot_query_vnni_kernel()
        } else {
            None
        };
        let batch_row_score = if use_default_kernel {
            Some(batch_row_score_kernel())
        } else {
            None
        };
        let base_keys_sorted = mats.len() > 1 && m0.keys_sorted();
        for (mi, (m, qv)) in mats.iter().zip(qvecs).enumerate() {
            let (qi, q_scale) = quantize_query(qv.as_ref());
            let sum_qi_simd = vnni_query_dot.map_or(0, |_| sum_i8_simd_prefix(&qi));
            let mut v = vec![f32::NAN; n];
            // Sorted unique keys fast-path: O(1) cursor on aligned/shifted layouts, galloping fallback for gaps,
            // and binary_search fallback if an out-of-order synthetic matrix is passed in tests (#206).
            let cursor_mode = mi > 0 && base_keys_sorted && m.keys_sorted();
            let score_range = |start: usize, v_chunk: &mut [f32], valid_chunk: &mut [bool]| {
                if mi == 0
                    && m.dim == qi.len()
                    && let Some(score_batch) = batch_row_score
                {
                    let end = start + v_chunk.len();
                    score_batch(
                        &m.q[start * m.dim..end * m.dim],
                        m.dim,
                        &m.scale[start..end],
                        &qi,
                        q_scale,
                        v_chunk,
                        valid_chunk,
                    );
                    return;
                }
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
                            let d = match vnni_query_dot {
                                Some(vnni) => vnni(row, &qi, sum_qi_simd),
                                None => dot(row, &qi),
                            };
                            *out = (d as f32) * (m.scale[j] * q_scale);
                        }
                        _ => *ok = false,
                    }
                }
            };
            let helpers = super::HelperSlots::acquire(requested_threads.saturating_sub(1));
            let threads = 1 + helpers.count();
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
            drop(helpers);
            cos.push(v);
        }
        let meta = DenseMeta::Matrix(Arc::clone(m0));
        match z_weights {
            Some(w) => Dense::blend_rows(meta, cos, w, &valid),
            None => Dense::blend_rows(meta, cos, &equal_weights(mats.len()), &valid),
        }
    }
    /// Large corpora: only the lexical shortlist is scored, from vectors fetched with one query per model and kind (#207).
    #[cfg(test)]
    pub(super) fn shortlist(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[impl AsRef<[f32]>],
        lex: &FxHashMap<(u8, i64), f64>,
    ) -> Result<Dense> {
        let equal = equal_weights(recipes.len());
        Self::shortlist_weighted(c, recipes, qvecs, lex, &equal)
    }

    #[cfg(test)]
    pub(super) fn shortlist_weighted(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[impl AsRef<[f32]>],
        lex: &FxHashMap<(u8, i64), f64>,
        z_weights: &[f64],
    ) -> Result<Dense> {
        let scan = super::search::scans_every_vector(c, recipes.iter().map(|r| r.1.as_str()))?;
        Self::shortlist_weighted_filtered(c, recipes, qvecs, lex, z_weights, &|_, _| true, !scan)
    }

    /// Exact selective scan: score ONLY the pre-filtered, sorted, deduplicated `keys` from the resident matrices.
    /// Zero ineligible or private rows are scanned or placed in the returned `Dense`, and blended z-scores/cosines
    /// match `scan_weighted` bit-for-bit over the same eligible set.
    pub(super) fn direct_scan_weighted(
        mats: &[Arc<Matrix>],
        qvecs: &[impl AsRef<[f32]>],
        verified: Option<&Verified>,
        keys: &[(u8, i64)],
        z_weights: &[f64],
    ) -> Dense {
        let m0 = &mats[0];
        let ascending = keys.windows(2).all(|w| w[0] < w[1]);
        let find = |m: &Matrix, cursor: &mut usize, key: (u8, i64)| {
            if ascending && m.keys_sorted() {
                seek_sorted_key(&m.keys, cursor, key)
            } else {
                m.keys.binary_search(&key).ok()
            }
        };
        let mut out_keys: Vec<(u8, i64)> = Vec::with_capacity(keys.len());
        let mut rows: Vec<usize> = Vec::with_capacity(keys.len());
        let mut cursor = 0usize;
        for &key in keys {
            if let Some(i) = find(m0, &mut cursor, key)
                && verified.is_none_or(|v| v.current[i])
            {
                out_keys.push(key);
                rows.push(i);
            }
        }
        let n = out_keys.len();
        let mut ok = vec![true; n];
        let mut cos: Vec<Vec<f32>> = Vec::with_capacity(mats.len());
        let dot = dot_kernel();
        let vnni_query_dot = dot_query_vnni_kernel();
        for (mi, (m, qv)) in mats.iter().zip(qvecs).enumerate() {
            let (qi, q_scale) = quantize_query(qv.as_ref());
            let sum_qi_simd = vnni_query_dot.map_or(0, |_| sum_i8_simd_prefix(&qi));
            let mut v = vec![f32::NAN; n];
            let mut cursor = 0usize;
            for (pos, (&key, &i0)) in out_keys.iter().zip(&rows).enumerate() {
                if !ok[pos] {
                    continue;
                }
                let j = if mi == 0 {
                    Some(i0)
                } else {
                    find(m, &mut cursor, key).filter(|&j| m.sigs[j] == m0.sigs[i0])
                };
                let Some(j) = j else {
                    ok[pos] = false;
                    continue;
                };
                let row = &m.q[j * m.dim..(j + 1) * m.dim];
                let d = match vnni_query_dot {
                    Some(vnni) => vnni(row, &qi, sum_qi_simd),
                    None => dot(row, &qi),
                };
                v[pos] = (d as f32) * (m.scale[j] * q_scale);
            }
            cos.push(v);
        }
        let meta = DenseMeta::Rows(Box::new(RowsMeta {
            matrix: Arc::clone(m0),
            keys: out_keys,
            rows,
        }));
        Dense::blend_rows(meta, cos, z_weights, &ok)
    }

    /// Exact selective fetch: fetch and score ONLY the pre-filtered, sorted, deduplicated `keys` from SQLite
    /// with one query per model and kind, without loading the full matrix or RaBitQ index.
    pub(super) fn direct_fetch_weighted(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[impl AsRef<[f32]>],
        keys: Vec<(u8, i64)>,
        z_weights: &[f64],
    ) -> Result<Dense> {
        Self::fetch_and_score_keys(c, recipes, qvecs, keys, z_weights)
    }

    pub(super) fn shortlist_weighted_filtered(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[impl AsRef<[f32]>],
        lex: &FxHashMap<(u8, i64), f64>,
        z_weights: &[f64],
        keep: &impl Fn(u8, i64) -> bool,
        include_rabitq: bool,
    ) -> Result<Dense> {
        let indices = if include_rabitq {
            recipes
                .iter()
                .map(|(_, identity, _)| super::cache::rabitq_index(c, identity))
                .collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        Self::shortlist_weighted_filtered_rabitq(c, recipes, qvecs, lex, z_weights, keep, &indices)
    }

    pub(super) fn shortlist_weighted_filtered_rabitq(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[impl AsRef<[f32]>],
        lex: &FxHashMap<(u8, i64), f64>,
        z_weights: &[f64],
        keep: &impl Fn(u8, i64) -> bool,
        rabitq_indices: &[Arc<super::rabitq::RabitqIndex>],
    ) -> Result<Dense> {
        let mut keys: Vec<(u8, i64)> = lex.keys().cloned().collect();
        // Models indexed together hold the same rows, so the filter usually runs once per query, not once per model.
        let mut mask = Vec::new();
        let mut masked: Option<&super::rabitq::RabitqIndex> = None;
        for (rabitq, qv) in rabitq_indices.iter().zip(qvecs) {
            if !masked.is_some_and(|m| m.same_rows(rabitq)) {
                rabitq.keep_mask_into(keep, &mut mask);
                masked = Some(rabitq);
            }
            keys.extend(rabitq.top_m_masked(qv.as_ref(), super::SHORTLIST, &mask)?);
        }
        keys.sort_unstable();
        keys.dedup();
        Self::fetch_and_score_keys(c, recipes, qvecs, keys, z_weights)
    }

    fn fetch_and_score_keys(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[impl AsRef<[f32]>],
        keys: Vec<(u8, i64)>,
        z_weights: &[f64],
    ) -> Result<Dense> {
        let mut text = String::new();
        let mut spans = vec![(0usize, 0usize); keys.len()];
        let mut cos: Vec<Vec<f32>> = vec![vec![f32::NAN; keys.len()]; recipes.len()];
        let mut ok = vec![true; keys.len()];
        let mut matched = vec![false; keys.len()];
        // Keys still in play for one model and kind: their positions, and their ids (ascending) bound as one JSON array.
        let mut active: Vec<usize> = Vec::with_capacity(keys.len());
        let mut ids: Vec<i64> = Vec::with_capacity(keys.len());
        let chunk_end = keys.partition_point(|&(k, _)| k == 0);
        let mut stmt = prepare_shortlist(c)?;
        let dot_fn = dot_kernel();
        let vnni_query_dot = dot_query_vnni_kernel();
        for (mi, ((_, identity, _), qv)) in recipes.iter().zip(qvecs).enumerate() {
            let (qi, q_scale) = quantize_query(qv.as_ref());
            let sum_qi_simd = vnni_query_dot.map_or(0, |_| sum_i8_simd_prefix(&qi));
            matched.fill(false);
            for (kind_name, range) in [("chunk", 0..chunk_end), ("record", chunk_end..keys.len())] {
                active.clear();
                active.extend(range.filter(|&i| ok[i]));
                if active.is_empty() {
                    continue;
                }
                ids.clear();
                ids.extend(active.iter().map(|&i| keys[i].1));
                let ids_json = serde_json::to_string(&ids)?;
                let mut rows = stmt.query(rusqlite::params![identity, kind_name, ids_json])?;
                while let Some(r) = rows.next()? {
                    let id: i64 = r.get(0)?;
                    let sig = r.get_ref(1)?.as_str()?;
                    let blob = r.get_ref(2)?.as_blob()?;
                    let Ok(pos) = ids.binary_search(&id) else {
                        continue;
                    };
                    let i = active[pos];
                    if mi != 0 && text[spans[i].0..spans[i].1] != *sig {
                        continue; // stays unmatched
                    }
                    let scale = check_blob(blob)?;
                    if blob.len() != 4 + qi.len() {
                        bail!("query vector has the wrong dimension");
                    }
                    if mi == 0 {
                        let start = text.len();
                        text.push_str(sig);
                        spans[i] = (start, text.len());
                    }
                    matched[i] = true;
                    let dot = match vnni_query_dot {
                        Some(vnni) => vnni(blob_i8(blob), &qi, sum_qi_simd),
                        None => dot_fn(blob_i8(blob), &qi),
                    };
                    cos[mi][i] = (dot as f32) * (scale * q_scale);
                }
            }
            for (ok, matched) in ok.iter_mut().zip(&matched) {
                *ok &= *matched;
            }
        }
        let meta = DenseMeta::Fetched(Box::new(FetchedMeta { keys, text, spans }));
        Ok(Dense::blend_rows(meta, cos, z_weights, &ok))
    }
    pub(super) fn get(&self, key: &(u8, i64)) -> Option<(f64, f64, &str)> {
        let i = self.meta.keys().binary_search(key).ok()?;
        (!self.z[i].is_nan()).then(|| (self.z[i] as f64, self.cos[i] as f64, self.meta.sig(i)))
    }
    /// The `n` best keys by blended score (ties by key).
    pub(super) fn top(&self, n: usize) -> Vec<(u8, i64)> {
        if n == 0 {
            return Vec::new();
        }
        #[derive(Clone, Copy)]
        struct Entry {
            key: (u8, i64),
            z: f32,
        }
        impl PartialEq for Entry {
            fn eq(&self, other: &Self) -> bool {
                self.key == other.key && self.z.to_bits() == other.z.to_bits()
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
                // Reverse order so BinaryHeap::peek() is the worst item in the top-n.
                other
                    .z
                    .total_cmp(&self.z)
                    .then_with(|| self.key.cmp(&other.key))
            }
        }
        let keys = self.meta.keys();
        let mut heap = std::collections::BinaryHeap::with_capacity(n.min(keys.len()));
        for (&key, &z) in keys.iter().zip(&self.z) {
            if z.is_nan() {
                continue;
            }
            let entry = Entry { key, z };
            if heap.len() < n {
                heap.push(entry);
            } else if let Some(mut worst) = heap.peek_mut()
                && entry < *worst
            {
                *worst = entry;
            }
        }
        heap.into_sorted_vec().into_iter().map(|e| e.key).collect()
    }
}

// ------------------------------------------------------------------ offline scoring
/// An in-memory int8 corpus for offline measurement (`examples/embed_bench.rs`, #1270). It holds no scoring code of its own:
/// rows are quantized, validated, scored and ranked by the functions a search uses.
pub struct Int8Corpus {
    matrix: Arc<Matrix>,
    norm_sq: Vec<f64>,
}
impl Int8Corpus {
    /// Quantize equal-width vectors; a row a search would refuse as a damaged vector is refused here too.
    pub fn new(rows: &[impl AsRef<[f32]>]) -> Result<Self> {
        let dim = rows.first().map_or(0, |r| r.as_ref().len());
        let mut matrix = Matrix {
            dim,
            keys: Vec::with_capacity(rows.len()),
            sigs: SigStore::with_capacity(rows.len()),
            scale: Vec::with_capacity(rows.len()),
            q: Vec::with_capacity(dim * rows.len()),
        };
        let mut norm_sq = Vec::with_capacity(rows.len());
        let mut blob = Vec::with_capacity(4 + dim);
        for (i, row) in rows.iter().enumerate() {
            if dim == 0 || row.as_ref().len() != dim {
                bail!("vector {i} has the wrong dimension");
            }
            if row.as_ref().iter().any(|x| !x.is_finite()) {
                bail!("vector {i} is not finite");
            }
            blob.clear();
            quantize_into(row.as_ref(), &mut blob);
            let scale = check_blob(&blob)?;
            norm_sq.push(blob_norm_sq(&blob, scale));
            matrix.keys.push((0, i as i64));
            matrix.sigs.push("");
            matrix.scale.push(scale);
            matrix.q.extend_from_slice(blob_i8(&blob));
        }
        if matrix.keys.is_empty() {
            bail!("empty corpus");
        }
        Ok(Self {
            matrix: Arc::new(matrix),
            norm_sq,
        })
    }

    /// The squared norm of each stored row, as `check_blob` measured it.
    pub fn norm_sq(&self) -> &[f64] {
        &self.norm_sq
    }

    /// The `n` best rows for `query` as `(row, int8 cosine)`, ties going to the lower row.
    pub fn top(&self, query: &[f32], n: usize) -> Result<Vec<(usize, f64)>> {
        if query.len() != self.matrix.dim {
            bail!("query vector has the wrong dimension");
        }
        if query.iter().any(|x| !x.is_finite()) {
            bail!("query vector is not finite");
        }
        let dense = Dense::scan_weighted(
            std::slice::from_ref(&self.matrix),
            &[query],
            None,
            |_, _| true,
            &[1.0],
        );
        Ok(dense
            .top(n)
            .into_iter()
            .filter_map(|key| dense.get(&key).map(|(_, cos, _)| (key.1 as usize, cos)))
            .collect())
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
pub(crate) fn zscore_stats<I>(len: usize, values: impl Fn() -> I) -> (f64, f64)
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
        .filter_map(|(i, c)| c.lex.filter(|l| l.is_finite() && *l > 0.0).map(|l| (i, l)))
        .collect();
    let mut den: Vec<(usize, f64)> = cands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.dense.filter(|d| d.is_finite()).map(|d| (i, d)))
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
    out.sort_unstable_by(order);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::cache::{Matrix, SigStore, Verified, matrix};
    use crate::semantic::embed_cache_tests::deterministic_vec;
    use crate::semantic::quant::{dot_i8, dot_i8_scalar, quantize, quantize_query};
    use crate::semantic::{ALPHA, DIM, MIGRATION, POOL};
    use rusqlite::{Connection, params};
    use rustc_hash::FxHashMap;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn cand(kind: u8, id: i64, lex: Option<f64>, dense: Option<f64>) -> Cand {
        Cand {
            kind,
            id,
            lex,
            dense,
            dense_cos: None,
        }
    }

    /// The previous `fuse` (two full stable sorts, then truncate), kept as the reference for the select-based one.
    fn fuse_full_sort(cands: &[Cand], pool: usize, alpha: f64) -> Vec<(usize, f64)> {
        let order = |a: &(usize, f64), b: &(usize, f64)| {
            b.1.total_cmp(&a.1)
                .then(cands[a.0].kind.cmp(&cands[b.0].kind))
                .then(cands[a.0].id.cmp(&cands[b.0].id))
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
        lex.sort_by(order);
        den.sort_by(order);
        lex.truncate(pool);
        den.truncate(pool);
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

    #[test]
    fn non_finite_cosines_do_not_poison_the_finite_rows() {
        let meta = |len: usize| {
            DenseMeta::Owned(Box::new(OwnedMeta {
                keys: (0..len).map(|i| (0, i as i64)).collect(),
                sigs: vec!["".into(); len],
            }))
        };
        let clean = Dense::blend(meta(2), vec![vec![0.2, 0.8]]);
        let got = Dense::blend(
            meta(5),
            vec![vec![0.2, 0.8, f32::INFINITY, f32::NEG_INFINITY, f32::NAN]],
        );
        assert_eq!(got.z[..2], clean.z[..]);
        assert_eq!(got.cos[..2], clean.cos[..]);
        assert!(got.z[..2].iter().all(|z| z.is_finite()));
        assert!(got.z[2..].iter().chain(&got.cos[2..]).all(|x| x.is_nan()));
    }

    #[test]
    fn fuse_ignores_non_finite_scores() {
        let c = [
            cand(0, 1, Some(2.0), Some(0.5)),
            cand(0, 2, Some(1.0), Some(-0.5)),
            cand(0, 3, Some(f64::INFINITY), Some(f64::NAN)),
            cand(0, 4, Some(f64::NAN), Some(f64::INFINITY)),
        ];
        let got = fuse(&c, 10, 0.5);
        assert_eq!(got, fuse(&c[..2], 10, 0.5));
        assert!(got.iter().all(|x| x.1.is_finite()));
        assert!(fuse(&c[2..], 10, 0.5).is_empty());
    }

    #[test]
    fn fuse_matches_the_full_sort_reference_with_ties() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |m: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % m
        };
        for round in 0..300 {
            let n = next(60) as usize;
            // Few distinct scores, so ties are everywhere; a small id range also repeats (kind, id) pairs.
            let c: Vec<Cand> = (0..n)
                .map(|_| {
                    let lex = (next(4) != 0).then(|| next(5) as f64 * 0.5);
                    let dense = (next(4) != 0).then(|| next(5) as f64 * 0.25 - 0.5);
                    Cand {
                        kind: next(2) as u8,
                        id: next(25) as i64,
                        lex,
                        dense,
                        dense_cos: None,
                    }
                })
                .collect();
            for pool in [0, 1, 2, 5, 17, 100] {
                for alpha in [0.0, 0.55, 1.0] {
                    let (new, old) = (fuse(&c, pool, alpha), fuse_full_sort(&c, pool, alpha));
                    assert_eq!(new.len(), old.len(), "round {round} pool {pool}");
                    for (a, b) in new.iter().zip(&old) {
                        assert_eq!(a.0, b.0, "round {round} pool {pool} alpha {alpha}");
                        assert_eq!(a.1.to_bits(), b.1.to_bits(), "round {round} pool {pool}");
                    }
                }
            }
        }
    }

    #[test]
    fn fusion_blends_both_signals_and_breaks_ties_by_id() {
        // doc 1 is best lexically, doc 2 best densely, doc 3 is decent on both: the blend must put 3 first at alpha 0.5.
        let c = vec![
            cand(0, 1, Some(9.0), Some(-1.0)),
            cand(0, 2, Some(1.0), Some(2.0)),
            cand(0, 3, Some(7.0), Some(1.5)),
        ];
        let out: Vec<i64> = fuse(&c, 100, 0.5).iter().map(|(i, _)| c[*i].id).collect();
        assert_eq!(out[0], 3);
        let tie = vec![
            cand(0, 5, Some(1.0), Some(1.0)),
            cand(0, 4, Some(1.0), Some(1.0)),
        ];
        let out: Vec<i64> = fuse(&tie, 100, 0.55)
            .iter()
            .map(|(i, _)| tie[*i].id)
            .collect();
        assert_eq!(out, vec![4, 5]);
    }

    #[test]
    fn fusion_falls_back_to_the_signal_that_exists() {
        let only_dense = vec![cand(0, 1, None, Some(0.1)), cand(0, 2, None, Some(0.9))];
        let out: Vec<i64> = fuse(&only_dense, 100, 0.55)
            .iter()
            .map(|(i, _)| only_dense[*i].id)
            .collect();
        assert_eq!(out, vec![2, 1]);
        let only_lex = vec![cand(0, 1, Some(1.0), None), cand(0, 2, Some(3.0), None)];
        let out: Vec<i64> = fuse(&only_lex, 100, 0.55)
            .iter()
            .map(|(i, _)| only_lex[*i].id)
            .collect();
        assert_eq!(out, vec![2, 1]);
        assert!(fuse(&[], 100, 0.55).is_empty());
    }

    /// #666: the only keyword hit keeps an edge over a candidate without one that is a little closer by meaning (dense z-scores
    /// 0.70 and 1.26). Before, a single hit had z = 0, the same as the candidates without a hit, so dense alone decided.
    #[test]
    fn a_single_keyword_hit_beats_a_slightly_closer_candidate_without_one() {
        let c = vec![
            cand(0, 1, Some(8.0), Some(0.0)),
            cand(0, 2, None, Some(0.2)),
            cand(0, 3, None, Some(-0.6)),
            cand(0, 4, None, Some(-0.6)),
        ];
        let out: Vec<i64> = fuse(&c, 100, ALPHA).iter().map(|(i, _)| c[*i].id).collect();
        assert_eq!(out, vec![1, 2, 3, 4]);
    }

    #[test]
    fn zscore_of_a_constant_is_zero_not_nan() {
        assert_eq!(zscore(&[2.0, 2.0, 2.0]), vec![0.0, 0.0, 0.0]);
    }

    /// Named fast-path equivalence test (#354): `Dense::scan` (used <= `SCAN_LIMIT`) and
    /// `Dense::shortlist` (used > `SCAN_LIMIT`) must produce identical blended z-scores,
    /// identical mismatch exclusions, and identical fused rankings + tie-breaks on the same candidate set.
    #[test]
    fn fast_path_equivalence_scan_and_shortlist_match_on_shared_candidates() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("equiv.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let unit = |a: f64, b: f64| -> Vec<f32> {
            let mut v = vec![0.0; DIM];
            v[0] = a;
            v[1] = b;
            let norm = (a * a + b * b).sqrt();
            v[0] /= norm;
            v[1] /= norm;
            v.into_iter().map(|x| x as f32).collect()
        };
        struct Entry {
            kind: u8,
            id: i64,
            s1: &'static str,
            s2: &'static str,
            v1: (f64, f64),
            v2: (f64, f64),
        }
        let entries = [
            Entry {
                kind: 0,
                id: 1,
                s1: "sig1",
                s2: "sig1",
                v1: (1.0, 0.0),
                v2: (0.9, 0.1),
            },
            Entry {
                kind: 0,
                id: 2,
                s1: "sig2",
                s2: "sig2",
                v1: (0.6, 0.8),
                v2: (0.5, 0.85),
            },
            // Exact dense tie with chunk 4 to verify deterministic id tie-breaking
            Entry {
                kind: 0,
                id: 3,
                s1: "sig3",
                s2: "sig3",
                v1: (0.8, 0.6),
                v2: (0.7, 0.7),
            },
            Entry {
                kind: 0,
                id: 4,
                s1: "sig4",
                s2: "sig4",
                v1: (0.8, 0.6),
                v2: (0.7, 0.7),
            },
            // Cross-model signature mismatch: both paths must exclude this candidate
            Entry {
                kind: 0,
                id: 5,
                s1: "sig5-a",
                s2: "sig5-b",
                v1: (1.0, 0.0),
                v2: (1.0, 0.0),
            },
            // Record entry to cover both kind=0 and kind=1
            Entry {
                kind: 1,
                id: 10,
                s1: "rsig",
                s2: "rsig",
                v1: (0.2, 0.98),
                v2: (0.3, 0.95),
            },
        ];
        let mut lex: FxHashMap<(u8, i64), f64> = FxHashMap::default();
        for e in &entries {
            let kname = if e.kind == 1 { "record" } else { "chunk" };
            c.execute(
                "INSERT INTO embeddings VALUES('m1',?1,?2,?3,?4)",
                params![kname, e.id, e.s1, quantize(&unit(e.v1.0, e.v1.1))],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embeddings VALUES('m2',?1,?2,?3,?4)",
                params![kname, e.id, e.s2, quantize(&unit(e.v2.0, e.v2.1))],
            )
            .unwrap();
            lex.insert((e.kind, e.id), (e.id as f64) * 1.5);
        }
        let qvecs = vec![unit(1.0, 0.0), unit(0.95, 0.05)];
        let mats = vec![matrix(&c, "m1").unwrap(), matrix(&c, "m2").unwrap()];
        let recipes = vec![
            (PathBuf::from("m1"), "m1".to_string(), "{}".to_string()),
            (PathBuf::from("m2"), "m2".to_string(), "{}".to_string()),
        ];

        let scan_dense = Dense::scan(&mats, &qvecs, None, |_, _| true);
        let short_dense = Dense::shortlist(&c, &recipes, &qvecs, &lex).unwrap();

        // Both paths must exclude the mismatched signature entry (0, 5) identically.
        assert!(scan_dense.get(&(0, 5)).is_none());
        assert!(short_dense.get(&(0, 5)).is_none());

        // Exact blended z-score parity on every valid candidate.
        for e in &entries {
            if (e.kind, e.id) == (0, 5) {
                continue;
            }
            let (zs, cs, sig_s) = scan_dense.get(&(e.kind, e.id)).expect("scan hit");
            let (zh, ch, sig_h) = short_dense.get(&(e.kind, e.id)).expect("shortlist hit");
            assert_eq!(sig_s, sig_h);
            assert!(
                (zs - zh).abs() < 1e-5 && (cs - ch).abs() < 1e-5,
                "score drift on ({},{}): scan=({zs},{cs}) shortlist=({zh},{ch})",
                e.kind,
                e.id
            );
        }

        // Identical top-k ordering and tie-breaking.
        assert_eq!(scan_dense.top(10), short_dense.top(10));

        // Identical fused rankings when passed through the single canonical `fuse`.
        let build_cands = |d: &Dense| -> Vec<Cand> {
            entries
                .iter()
                .map(|e| {
                    let hit = d.get(&(e.kind, e.id));
                    Cand {
                        kind: e.kind,
                        id: e.id,
                        lex: lex.get(&(e.kind, e.id)).copied(),
                        dense: hit.map(|(z, _, _)| z),
                        dense_cos: hit.map(|(_, c, _)| c),
                    }
                })
                .collect()
        };
        let c_scan = build_cands(&scan_dense);
        let c_short = build_cands(&short_dense);
        let f_scan: Vec<(u8, i64)> = fuse(&c_scan, POOL, ALPHA)
            .into_iter()
            .map(|(i, _)| (c_scan[i].kind, c_scan[i].id))
            .collect();
        let f_short: Vec<(u8, i64)> = fuse(&c_short, POOL, ALPHA)
            .into_iter()
            .map(|(i, _)| (c_short[i].kind, c_short[i].id))
            .collect();
        assert_eq!(f_scan, f_short);
    }

    /// Named boundary test (#354): when the lexical shortlist omits a pure-dense candidate
    /// (as happens above `SCAN_LIMIT`), `Dense::shortlist` scores only the lexical subset
    /// deterministically without NaNs and preserves the exact relative order of shared hits.
    #[test]
    fn fast_path_shortlist_degrades_deterministically_when_pure_dense_hit_excluded() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("boundary.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute("INSERT INTO embedding_models VALUES('m1','{}','h',384)", [])
            .unwrap();
        let unit = |a: f64, b: f64| -> Vec<f32> {
            let mut v = vec![0.0; DIM];
            v[0] = a;
            v[1] = b;
            let norm = (a * a + b * b).sqrt();
            v[0] /= norm;
            v[1] /= norm;
            v.into_iter().map(|x| x as f32).collect()
        };
        // Chunk 1 is a pure-dense paraphrase (absent from lex); chunks 2 and 3 are in lex.
        for (id, a, b) in [(1, 1.0, 0.0), (2, 0.8, 0.6), (3, 0.2, 0.98)] {
            c.execute(
                "INSERT INTO embeddings VALUES('m1','chunk',?1,'sig',?2)",
                params![id, quantize(&unit(a, b))],
            )
            .unwrap();
        }
        let mut lex: FxHashMap<(u8, i64), f64> = FxHashMap::default();
        lex.insert((0, 2), 2.0);
        lex.insert((0, 3), 1.0);

        let qvecs = vec![unit(1.0, 0.0)];
        let mats = vec![matrix(&c, "m1").unwrap()];
        let recipes = vec![(PathBuf::from("m1"), "m1".to_string(), "{}".to_string())];

        let scan_dense = Dense::scan(&mats, &qvecs, None, |_, _| true);
        let short_dense = Dense::shortlist(&c, &recipes, &qvecs, &lex).unwrap();

        assert_eq!(scan_dense.top(3), vec![(0, 1), (0, 2), (0, 3)]);
        assert_eq!(short_dense.top(3), vec![(0, 2), (0, 3)]);
        assert!(short_dense.get(&(0, 1)).is_none());
        assert!(short_dense.get(&(0, 2)).unwrap().0.is_finite());
        assert!(short_dense.get(&(0, 3)).unwrap().0.is_finite());
    }

    /// #672: `Dense::scan` with `i8 x i8 -> i32` matches `f32` reference cosines within `< 0.002`
    /// and preserves top-100 ranking.
    #[test]
    fn dense_scan_int8_matches_f32_cosine_and_top100() {
        const D: usize = 768;
        const N: usize = 500;
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next_f64 = || -> f64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
            bits * 2.0 - 1.0
        };
        let mut unit_vec = || -> Vec<f32> {
            let mut v: Vec<f64> = (0..D).map(|_| next_f64()).collect();
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
            for x in &mut v {
                *x /= norm;
            }
            v.into_iter().map(|x| x as f32).collect()
        };

        let q = unit_vec();

        let mut keys = Vec::with_capacity(N);
        let mut sigs = SigStore::with_capacity(N);
        let mut scale = Vec::with_capacity(N);
        let mut q_data = Vec::with_capacity(N * D);
        let mut ref_cos = Vec::with_capacity(N);

        for i in 0..N {
            // Mix a planted signal with random noise so top-100 ranks have realistic separation.
            let mut v = unit_vec();
            let blend = i as f32 / N as f32;
            for (vi, &qi) in v.iter_mut().zip(&q) {
                *vi = *vi * (1.0 - 0.5 * blend) + qi * (0.5 * blend);
            }
            let norm = v.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>().sqrt();
            for x in &mut v {
                *x = (f64::from(*x) / norm) as f32;
            }
            let blob = quantize(&v);
            let s = f32::from_le_bytes(blob[..4].try_into().unwrap());
            let row: Vec<i8> = blob[4..].iter().map(|&b| b as i8).collect();
            let exact: f32 = row.iter().zip(&q).map(|(&b, &x)| b as f32 * x).sum::<f32>() * s;
            ref_cos.push(((0u8, i as i64), exact));
            keys.push((0u8, i as i64));
            sigs.push("s");
            scale.push(s);
            q_data.extend_from_slice(&row);
        }

        let mat = Arc::new(Matrix {
            dim: D,
            keys,
            sigs,
            scale,
            q: q_data,
        });
        let dense = Dense::scan(&[mat], &[q], None, |_, _| true);

        let mut max_diff = 0.0f64;
        for (i, &(_, exact)) in ref_cos.iter().enumerate() {
            let diff = (dense.cos[i] as f64 - exact as f64).abs();
            if diff > max_diff {
                max_diff = diff;
            }
        }
        assert!(
            max_diff < 0.002,
            "max cosine abs diff {max_diff} exceeded 0.002"
        );

        ref_cos.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let ref_top100: std::collections::HashSet<(u8, i64)> =
            ref_cos.iter().take(100).map(|(k, _)| *k).collect();
        let got_top100: std::collections::HashSet<(u8, i64)> = dense.top(100).into_iter().collect();
        let overlap = ref_top100.intersection(&got_top100).count();
        assert!(
            overlap >= 98,
            "expected >= 98/100 top-100 overlap, got {overlap}"
        );
    }

    /// Release-mode microbenchmark for #672 (`Dense::scan` `f32` vs `i8 x i8 -> i32`).
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release -p footnote-search bench_dense_scan_int8 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_dense_scan_int8() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_dense_scan_int8 (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        const D: usize = 768;
        let mut state = 0xfeed_face_cafe_beefu64;
        let mut next_f64 = || -> f64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
            bits * 2.0 - 1.0
        };
        let mut unit_vec = || -> Vec<f32> {
            let mut v: Vec<f64> = (0..D).map(|_| next_f64()).collect();
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
            for x in &mut v {
                *x /= norm;
            }
            v.into_iter().map(|x| x as f32).collect()
        };
        let q = unit_vec();

        for &n in &[10_000usize, 50_000usize] {
            let mut keys = Vec::with_capacity(n);
            let mut sigs = SigStore::with_capacity(n);
            let mut scale = Vec::with_capacity(n);
            let mut q_data = Vec::with_capacity(n * D);
            for i in 0..n {
                let v = unit_vec();
                let blob = quantize(&v);
                scale.push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                q_data.extend(blob[4..].iter().map(|&b| b as i8));
                keys.push((0u8, i as i64));
                sigs.push("s");
            }
            let mat = Arc::new(Matrix {
                dim: D,
                keys,
                sigs,
                scale,
                q: q_data,
            });
            let iters = 20;

            // Baseline: old i8->f32 inner loop
            let mut ref_out = vec![0.0f32; n];
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                for j in 0..n {
                    let row = &mat.q[j * D..(j + 1) * D];
                    ref_out[j] =
                        row.iter().zip(&q).map(|(b, x)| *b as f32 * x).sum::<f32>() * mat.scale[j];
                }
                std::hint::black_box(&ref_out);
            }
            let f32_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

            // New: i8 x i8 -> i32 inner loop
            let (qi, q_scale) = quantize_query(&q);
            let mut i8_out = vec![0.0f32; n];
            let t1 = std::time::Instant::now();
            for _ in 0..iters {
                for j in 0..n {
                    let row = &mat.q[j * D..(j + 1) * D];
                    i8_out[j] = (dot_i8(row, &qi) as f32) * (mat.scale[j] * q_scale);
                }
                std::hint::black_box(&i8_out);
            }
            let i8_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;

            let max_diff = ref_out
                .iter()
                .zip(&i8_out)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            println!(
                "N={n} D={D}: f32={f32_ms:.3} ms, i8={i8_ms:.3} ms, speedup={:.2}x, max_cos_diff={max_diff:.6}",
                f32_ms / i8_ms
            );
        }
    }

    /// #743: parallel chunked `Dense::scan` matches single-threaded `Dense::scan` bit-for-bit
    /// across edge row counts, non-multiple dimensions, tails, filtering, and multi-model mismatches.
    #[test]
    fn dense_scan_parallel_exact_parity_edge_counts_dims_and_multi_model() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_f64 = || -> f64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
            bits * 2.0 - 1.0
        };
        let mut unit_vec = |dim: usize| -> Vec<f32> {
            let mut v: Vec<f64> = (0..dim).map(|_| next_f64()).collect();
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
            for x in &mut v {
                *x /= norm;
            }
            v.into_iter().map(|x| x as f32).collect()
        };
        let assert_dense_bit_exact = |a: &Dense, b: &Dense, label: &str| {
            assert_eq!(a.cos.len(), b.cos.len(), "{label}: cos len");
            assert_eq!(a.z.len(), b.z.len(), "{label}: z len");
            for (i, (&ca, &cb)) in a.cos.iter().zip(&b.cos).enumerate() {
                assert_eq!(
                    ca.is_nan(),
                    cb.is_nan(),
                    "{label}: cos NaN mismatch at row {i}"
                );
                if !ca.is_nan() {
                    assert_eq!(
                        ca.to_bits(),
                        cb.to_bits(),
                        "{label}: cos bit mismatch at row {i}: {ca} vs {cb}"
                    );
                }
            }
            for (i, (&za, &zb)) in a.z.iter().zip(&b.z).enumerate() {
                assert_eq!(
                    za.is_nan(),
                    zb.is_nan(),
                    "{label}: z NaN mismatch at row {i}"
                );
                if !za.is_nan() {
                    assert_eq!(
                        za.to_bits(),
                        zb.to_bits(),
                        "{label}: z bit mismatch at row {i}: {za} vs {zb}"
                    );
                }
            }
            assert_eq!(a.top(100), b.top(100), "{label}: top(100) mismatch");
        };

        // 1. Edge row counts (including 0, 1, primes, and chunk-boundary tails) across thread counts.
        for &n in &[0usize, 1, 2, 3, 7, 15, 16, 17, 31, 32, 33, 127, 257] {
            let dim = 37usize;
            let q1 = unit_vec(dim);
            let q2 = unit_vec(dim);
            let mut m1 = Matrix {
                dim,
                keys: Vec::with_capacity(n),
                sigs: SigStore::with_capacity(n),
                scale: Vec::with_capacity(n),
                q: Vec::with_capacity(n * dim),
            };
            let mut m2 = Matrix {
                dim,
                keys: Vec::with_capacity(n),
                sigs: SigStore::with_capacity(n),
                scale: Vec::with_capacity(n),
                q: Vec::with_capacity(n * dim),
            };
            let mut current = Vec::with_capacity(n);
            for i in 0..n {
                let kind = u8::from(i % 5 == 0);
                let id = i as i64 + 1;
                let sig: Arc<str> = Arc::from(format!("sig-{i}"));
                let b1 = quantize(&unit_vec(dim));
                m1.keys.push((kind, id));
                m1.sigs.push(&sig);
                m1.scale
                    .push(f32::from_le_bytes(b1[..4].try_into().unwrap()));
                m1.q.extend(b1[4..].iter().map(|&b| b as i8));
                current.push(i % 11 != 0);

                // Omit every 13th row from m2 and mismatch every 17th row's signature.
                if i % 13 != 0 {
                    let b2 = quantize(&unit_vec(dim));
                    m2.keys.push((kind, id));
                    m2.sigs.push(&if i % 17 == 0 {
                        Arc::from(format!("stale-{i}"))
                    } else {
                        sig
                    });
                    m2.scale
                        .push(f32::from_le_bytes(b2[..4].try_into().unwrap()));
                    m2.q.extend(b2[4..].iter().map(|&b| b as i8));
                }
            }
            let verified = Verified {
                current,
                chunks: HashSet::new(),
                records: HashSet::new(),
            };
            let mats = [Arc::new(m1), Arc::new(m2)];
            let qvecs = [q1, q2];
            let keep = |_kind: u8, id: i64| id % 7 != 0;

            let seq = Dense::scan_with_options(
                &mats,
                &qvecs,
                Some(&verified),
                keep,
                dot_i8,
                usize::MAX,
                1,
            );
            for &threads in &[2usize, 4, 8, 16] {
                let par = Dense::scan_with_options(
                    &mats,
                    &qvecs,
                    Some(&verified),
                    keep,
                    dot_i8,
                    0,
                    threads,
                );
                assert_dense_bit_exact(&seq, &par, &format!("n={n} threads={threads}"));
            }
        }

        // 2. Edge dimensions (1, 15..17, 31..33, 383..385, 767..769) with scalar vs SIMD parity.
        for &dim in &[1usize, 15, 16, 17, 31, 32, 33, 383, 384, 385, 767, 768, 769] {
            let n = 65usize;
            let q = unit_vec(dim);
            let mut m = Matrix {
                dim,
                keys: Vec::with_capacity(n),
                sigs: SigStore::with_capacity(n),
                scale: Vec::with_capacity(n),
                q: Vec::with_capacity(n * dim),
            };
            let sig: Arc<str> = Arc::from("s");
            for i in 0..n {
                let blob = quantize(&unit_vec(dim));
                m.keys.push((0, i as i64));
                m.sigs.push(&sig);
                m.scale
                    .push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                m.q.extend(blob[4..].iter().map(|&b| b as i8));
            }
            let mats = [Arc::new(m)];
            let qvecs = [q];
            let seq_scalar = Dense::scan_with_options(
                &mats,
                &qvecs,
                None,
                |_, _| true,
                dot_i8_scalar,
                usize::MAX,
                1,
            );
            let par_simd = Dense::scan_with_options(&mats, &qvecs, None, |_, _| true, dot_i8, 0, 8);
            assert_dense_bit_exact(&seq_scalar, &par_simd, &format!("dim={dim}"));
        }
    }

    /// Release-mode benchmark for #743: single-threaded AVX2 `Dense::scan` vs parallel chunked
    /// `Dense::scan` (`std::thread::scope`) at N = 10_000, 50_000, 100_000, 250_000 for dim = 384 and 768.
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_parallel_dense_scan_743 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_parallel_dense_scan_743() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_parallel_dense_scan_743 (set FOOTNOTE_RUN_BENCHES=1 to run)");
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
        let avail_cpus = std::thread::available_parallelism().map_or(1, |p| p.get());
        let rounds = 15usize;
        let warmup = 2usize;

        let stats = |v: &[f64]| -> (f64, f64, f64, f64) {
            let mut s = v.to_vec();
            s.sort_by(|a, b| a.total_cmp(b));
            let med = s[s.len() / 2];
            let p95 = s[((s.len() as f64 * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(s.len() - 1)];
            (med, p95, s[0], s[s.len() - 1])
        };

        println!(
            "INFO: avx2={avx2_detected} avail_cpus={avail_cpus} rounds={rounds} warmup={warmup}"
        );
        for &dim in &[384usize, 768usize] {
            for &n in &[10_000usize, 50_000usize, 100_000usize, 250_000usize] {
                let mut state = 0xfeed_face_cafe_beefu64 ^ (dim as u64) ^ ((n as u64) << 16);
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
                let mut keys = Vec::with_capacity(n);
                let mut sigs = SigStore::with_capacity(n);
                let mut scale = Vec::with_capacity(n);
                let mut q_data = Vec::with_capacity(n * dim);
                let shared_sig: Arc<str> = Arc::from("s");
                for i in 0..n {
                    let v = unit_vec();
                    let blob = quantize(&v);
                    scale.push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                    q_data.extend(blob[4..].iter().map(|&b| b as i8));
                    keys.push((0u8, i as i64));
                    sigs.push(&shared_sig);
                }
                let mat = Arc::new(Matrix {
                    dim,
                    keys,
                    sigs,
                    scale,
                    q: q_data,
                });
                let mats = [Arc::clone(&mat)];
                let qvecs = [q];

                for &max_threads in &[4usize, 8usize, 16usize] {
                    let mut single_ms = Vec::with_capacity(rounds);
                    let mut par_ms = Vec::with_capacity(rounds);

                    for r in 0..(warmup + rounds) {
                        let (dt_s, dt_p) = if r % 2 == 0 {
                            let t0 = std::time::Instant::now();
                            let d0 = Dense::scan_with_options(
                                &mats,
                                &qvecs,
                                None,
                                |_, _| true,
                                dot_i8,
                                usize::MAX,
                                1,
                            );
                            std::hint::black_box(&d0);
                            let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                            let t1 = std::time::Instant::now();
                            let d1 = Dense::scan_with_options(
                                &mats,
                                &qvecs,
                                None,
                                |_, _| true,
                                dot_i8,
                                0,
                                max_threads,
                            );
                            std::hint::black_box(&d1);
                            let dt_p = t1.elapsed().as_secs_f64() * 1000.0;

                            assert_eq!(d0.cos, d1.cos);
                            assert_eq!(d0.z, d1.z);
                            assert_eq!(d0.top(100), d1.top(100));
                            (dt_s, dt_p)
                        } else {
                            let t1 = std::time::Instant::now();
                            let d1 = Dense::scan_with_options(
                                &mats,
                                &qvecs,
                                None,
                                |_, _| true,
                                dot_i8,
                                0,
                                max_threads,
                            );
                            std::hint::black_box(&d1);
                            let dt_p = t1.elapsed().as_secs_f64() * 1000.0;

                            let t0 = std::time::Instant::now();
                            let d0 = Dense::scan_with_options(
                                &mats,
                                &qvecs,
                                None,
                                |_, _| true,
                                dot_i8,
                                usize::MAX,
                                1,
                            );
                            std::hint::black_box(&d0);
                            let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                            assert_eq!(d0.cos, d1.cos);
                            assert_eq!(d0.z, d1.z);
                            assert_eq!(d0.top(100), d1.top(100));
                            (dt_s, dt_p)
                        };
                        if r >= warmup {
                            single_ms.push(dt_s);
                            par_ms.push(dt_p);
                        }
                    }

                    let (sm, sp95, smin, smax) = stats(&single_ms);
                    let (pm, pp95, pmin, pmax) = stats(&par_ms);
                    println!(
                        "BENCH dim={dim} n={n} threads={max_threads}: single_med={sm:.3} (p95={sp95:.3}, min={smin:.3}, max={smax:.3}) par_med={pm:.3} (p95={pp95:.3}, min={pmin:.3}, max={pmax:.3}) speedup={:.3}x",
                        sm / pm
                    );
                }
            }
        }
    }

    #[test]
    fn scan_base_key_order_cases_808() {
        fn matrix_for(keys: &[i64]) -> Arc<Matrix> {
            let mut sigs = SigStore::default();
            let sig: Arc<str> = Arc::from("s");
            for _ in keys {
                sigs.push(&sig);
            }
            Arc::new(Matrix {
                dim: 1,
                keys: keys.iter().map(|&id| (0, id)).collect(),
                sigs,
                scale: vec![1.0; keys.len()],
                q: keys.iter().map(|&id| id as i8).collect(),
            })
        }
        for base in [&[1, 2, 3, 4][..], &[3, 1, 4, 2][..]] {
            for secondary in [
                &[1, 2, 3, 4][..],
                &[0, 1, 2, 3, 4][..],
                &[1, 3, 4][..],
                &[3, 1, 4, 2][..],
            ] {
                for count in 1..=3 {
                    let mut mats = vec![matrix_for(base)];
                    for _ in 1..count {
                        mats.push(matrix_for(secondary));
                    }
                    let qvecs = vec![vec![1.0]; count];
                    let got = Dense::scan_with_options(
                        &mats,
                        &qvecs,
                        None,
                        |_, _| true,
                        dot_i8,
                        usize::MAX,
                        1,
                    );
                    // The old path uses binary_search whenever either key set is unsorted.
                    let mut per_model = vec![vec![f32::NAN; base.len()]; count];
                    let (qi, qs) = quantize_query(&qvecs[0]);
                    for (i, &id) in base.iter().enumerate() {
                        let indices: Option<Vec<usize>> = (0..count)
                            .map(|mi| {
                                if mi == 0 {
                                    Some(i)
                                } else {
                                    mats[mi].keys.binary_search(&(0, id)).ok()
                                }
                            })
                            .collect();
                        if let Some(indices) = indices {
                            for (mi, j) in indices.into_iter().enumerate() {
                                per_model[mi][i] = dot_i8(&mats[mi].q[j..j + 1], &qi) as f32 * qs;
                            }
                        }
                    }
                    let expected = Dense::blend(DenseMeta::Matrix(Arc::clone(&mats[0])), per_model);
                    assert_eq!(got.top(10), expected.top(10));
                    for (a, b) in got
                        .z
                        .iter()
                        .zip(&expected.z)
                        .chain(got.cos.iter().zip(&expected.cos))
                    {
                        assert!(
                            a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()),
                            "base={base:?} secondary={secondary:?} count={count}"
                        );
                    }
                }
            }
        }
    }

    /// Measures the key-order validation portion of the scan, not the complete scan.
    #[test]
    #[ignore]
    fn bench_base_key_order_808() {
        use std::hint::black_box;
        use std::time::Instant;
        let keys: Vec<(u8, i64)> = (0..100_000).map(|i| (0, i)).collect();
        let rounds = 200;
        for count in 1..=3 {
            let mut before = 0u128;
            let mut after = 0u128;
            for round in 0..rounds {
                let run = |old: bool| {
                    let start = Instant::now();
                    if old {
                        for mi in 0..count {
                            black_box(
                                mi > 0
                                    && black_box(&keys).windows(2).all(|w| w[0] < w[1])
                                    && black_box(&keys).windows(2).all(|w| w[0] < w[1]),
                            );
                        }
                    } else {
                        let sorted = count > 1 && black_box(&keys).windows(2).all(|w| w[0] < w[1]);
                        for mi in 0..count {
                            black_box(
                                mi > 0
                                    && sorted
                                    && black_box(&keys).windows(2).all(|w| w[0] < w[1]),
                            );
                        }
                    }
                    start.elapsed().as_nanos()
                };
                if round % 2 == 0 {
                    before += run(true);
                    after += run(false);
                } else {
                    after += run(false);
                    before += run(true);
                }
            }
            println!(
                "models={count} keys=100000 rounds={rounds} before_total_ns={before} after_total_ns={after}"
            );
        }
    }

    #[test]
    fn scan_cursor_matches_binary_search_for_shifted_omitted_and_sparse_keys() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut unit = |dim: usize| -> Vec<f32> {
            let mut v = Vec::with_capacity(dim);
            for _ in 0..dim {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                v.push(((rng >> 11) as f64 / ((1u64 << 53) as f64)) * 2.0 - 1.0);
            }
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
            v.iter_mut().for_each(|x| *x /= norm);
            v.into_iter().map(|x| x as f32).collect()
        };
        let dim = 64usize;
        let q1 = unit(dim);
        let q2 = unit(dim);

        let mut m0 = Matrix {
            dim,
            keys: Vec::new(),
            sigs: SigStore::default(),
            scale: Vec::new(),
            q: Vec::new(),
        };
        let mut m1 = Matrix {
            dim,
            keys: Vec::new(),
            sigs: SigStore::default(),
            scale: Vec::new(),
            q: Vec::new(),
        };

        // Main keys in m0; m1 gets shifted leading rows, sparse gaps, omitted keys, and mismatched sigs.
        let mut m1_rows = Vec::new();
        for extra in 1..=5i64 {
            m1_rows.push(((0, extra), Arc::from("extra"), quantize(&unit(dim))));
        }
        for i in 0..160i64 {
            let kind = u8::from(i >= 130);
            let id = 100 + i * 3;
            let sig: Arc<str> = Arc::from(format!("sig-{kind}-{id}"));
            let b0 = quantize(&unit(dim));
            m0.keys.push((kind, id));
            m0.sigs.push(&sig);
            m0.scale
                .push(f32::from_le_bytes(b0[..4].try_into().unwrap()));
            m0.q.extend(b0[4..].iter().map(|&x| x as i8));

            if i == 40 {
                for g in 1..=25 {
                    m1_rows.push(((kind, id + g), Arc::from("gap"), quantize(&unit(dim))));
                }
            }
            if i % 9 != 0 {
                m1_rows.push((
                    (kind, id),
                    if i % 15 == 0 {
                        Arc::from("mismatch")
                    } else {
                        sig
                    },
                    quantize(&unit(dim)),
                ));
            }
        }
        m1_rows.sort_by_key(|(k, _, _)| *k);
        m1_rows.dedup_by_key(|(k, _, _)| *k);
        for (k, sig, blob) in m1_rows {
            m1.keys.push(k);
            m1.sigs.push(&sig);
            m1.scale
                .push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
            m1.q.extend(blob[4..].iter().map(|&x| x as i8));
        }

        // Reference via binary_search.
        let mut valid: Vec<bool> = m0
            .keys
            .iter()
            .map(|&(k, id)| k == 1 || !(130..=170).contains(&id))
            .collect();
        let (qi0, qs0) = quantize_query(&q1);
        let (qi1, qs1) = quantize_query(&q2);
        let mut c0 = vec![f32::NAN; m0.keys.len()];
        let mut c1 = vec![f32::NAN; m0.keys.len()];
        for (i, &key) in m0.keys.iter().enumerate() {
            if !valid[i] {
                continue;
            }
            let Some(j) = m1.keys.binary_search(&key).ok() else {
                valid[i] = false;
                continue;
            };
            if m1.sigs[j] != m0.sigs[i] {
                valid[i] = false;
                continue;
            }
            let r0 = &m0.q[i * dim..(i + 1) * dim];
            c0[i] = (dot_i8(r0, &qi0) as f32) * (m0.scale[i] * qs0);
            let r1 = &m1.q[j * dim..(j + 1) * dim];
            c1[i] = (dot_i8(r1, &qi1) as f32) * (m1.scale[j] * qs1);
        }
        for i in 0..m0.keys.len() {
            if !valid[i] {
                c0[i] = f32::NAN;
                c1[i] = f32::NAN;
            }
        }
        let m0 = Arc::new(m0);
        let m1 = Arc::new(m1);
        let expected = Dense::blend(DenseMeta::Matrix(Arc::clone(&m0)), vec![c0, c1]);
        let mats = [m0, m1];
        let qvecs = [q1, q2];
        let keep = |kind: u8, id: i64| kind == 1 || !(130..=170).contains(&id);

        for (threshold, threads) in [(usize::MAX, 1), (0, 4)] {
            let got =
                Dense::scan_with_options(&mats, &qvecs, None, keep, dot_i8, threshold, threads);
            assert_eq!(got.top(50), expected.top(50));
            for i in 0..expected.z.len() {
                if expected.z[i].is_nan() {
                    assert!(got.z[i].is_nan());
                    assert!(got.cos[i].is_nan());
                } else {
                    assert_eq!(got.z[i].to_bits(), expected.z[i].to_bits());
                    assert_eq!(got.cos[i].to_bits(), expected.cos[i].to_bits());
                }
            }
        }
    }

    #[test]
    fn batched_shortlist_spans_multiple_in_batches_and_matches_scan() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = crate::store::open(&t.path().join("batch_shortlist.db"), true).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let mut lex: FxHashMap<(u8, i64), f64> = FxHashMap::default();
        // 610 chunks + 20 records exercises multiple 250-id IN batches.
        let tx = c.unchecked_transaction().unwrap();
        for i in 1..=630i64 {
            let kind_u8 = u8::from(i > 610);
            let kname = if kind_u8 == 1 { "record" } else { "chunk" };
            let id = if kind_u8 == 1 { i - 610 } else { i };
            let v1 = deterministic_vec("m1", &format!("v1-{i}"), DIM);
            let v2 = deterministic_vec("m2", &format!("v2-{i}"), DIM);
            let sig1 = format!("sig-{i}");
            let sig2 = if i % 41 == 0 {
                format!("stale-{i}")
            } else {
                sig1.clone()
            };
            tx.execute(
                "INSERT INTO embeddings VALUES('m1',?1,?2,?3,?4)",
                params![kname, id, sig1, quantize(&v1)],
            )
            .unwrap();
            if i % 53 != 0 {
                tx.execute(
                    "INSERT INTO embeddings VALUES('m2',?1,?2,?3,?4)",
                    params![kname, id, sig2, quantize(&v2)],
                )
                .unwrap();
            }
            lex.insert((kind_u8, id), (i as f64) * 0.5);
        }
        tx.commit().unwrap();

        let qvecs = vec![
            deterministic_vec("m1", "query-1", DIM),
            deterministic_vec("m2", "query-2", DIM),
        ];
        let mats = vec![matrix(&c, "m1").unwrap(), matrix(&c, "m2").unwrap()];
        let recipes = vec![
            (PathBuf::from("m1"), "m1".to_string(), "{}".to_string()),
            (PathBuf::from("m2"), "m2".to_string(), "{}".to_string()),
        ];

        let scan_dense = Dense::scan(&mats, &qvecs, None, |_, _| true);
        let short_dense = Dense::shortlist(&c, &recipes, &qvecs, &lex).unwrap();

        assert_eq!(scan_dense.top(50), short_dense.top(50));
        for &(k, id) in lex.keys() {
            let s = scan_dense.get(&(k, id));
            let h = short_dense.get(&(k, id));
            assert_eq!(s.is_some(), h.is_some(), "presence mismatch on ({k},{id})");
            if let (Some((zs, cs, sigs)), Some((zh, ch, sigh))) = (s, h) {
                assert_eq!(sigs, sigh);
                assert!((zs - zh).abs() < 1e-6 && (cs - ch).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn weighted_dense_scan_and_shortlist_match_bit_for_bit() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = crate::store::open(&t.path().join("weighted_shortlist.db"), true).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let mut lex: FxHashMap<(u8, i64), f64> = FxHashMap::default();
        let tx = c.unchecked_transaction().unwrap();
        for i in 1..=280i64 {
            let kind_u8 = u8::from(i > 260);
            let kname = if kind_u8 == 1 { "record" } else { "chunk" };
            let id = if kind_u8 == 1 { i - 260 } else { i };
            let v1 = deterministic_vec("m1", &format!("v1-{i}"), DIM);
            let v2 = deterministic_vec("m2", &format!("v2-{i}"), DIM);
            let sig = format!("sig-{i}");
            tx.execute(
                "INSERT INTO embeddings VALUES('m1',?1,?2,?3,?4)",
                params![kname, id, sig, quantize(&v1)],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO embeddings VALUES('m2',?1,?2,?3,?4)",
                params![kname, id, sig, quantize(&v2)],
            )
            .unwrap();
            lex.insert((kind_u8, id), (i as f64) * 0.25);
        }
        tx.commit().unwrap();

        let qvecs = vec![
            deterministic_vec("m1", "query-1", DIM),
            deterministic_vec("m2", "query-2", DIM),
        ];
        let mats = vec![matrix(&c, "m1").unwrap(), matrix(&c, "m2").unwrap()];
        let recipes = vec![
            (PathBuf::from("m1"), "m1".to_string(), "{}".to_string()),
            (PathBuf::from("m2"), "m2".to_string(), "{}".to_string()),
        ];
        let weights = [1.0, 0.0];
        let scan_w = Dense::scan_weighted(&mats, &qvecs, None, |_, _| true, &weights);
        let short_w = Dense::shortlist_weighted(&c, &recipes, &qvecs, &lex, &weights).unwrap();
        let scan_m1_only = Dense::scan(&mats[..1], &qvecs[..1], None, |_, _| true);
        let scan_equal = Dense::scan(&mats, &qvecs, None, |_, _| true);

        assert_eq!(scan_w.top(50), short_w.top(50));
        assert_eq!(scan_w.top(50), scan_m1_only.top(50));
        for &(k, id) in lex.keys() {
            let (zw, cw, sigw) = scan_w.get(&(k, id)).unwrap();
            let (zh, ch, sigh) = short_w.get(&(k, id)).unwrap();
            let (zm1, _, _) = scan_m1_only.get(&(k, id)).unwrap();
            let (_, ceq, _) = scan_equal.get(&(k, id)).unwrap();
            assert_eq!(sigw, sigh);
            assert_eq!(
                zw.to_bits(),
                zh.to_bits(),
                "scan/shortlist weighted z mismatch on ({k},{id})"
            );
            assert_eq!(
                cw.to_bits(),
                ch.to_bits(),
                "scan/shortlist cos mismatch on ({k},{id})"
            );
            assert_eq!(
                zw.to_bits(),
                zm1.to_bits(),
                "z must match model 0 alone when w=[1,0]"
            );
            assert_eq!(
                cw.to_bits(),
                ceq.to_bits(),
                "dense_cosine must retain unweighted 50/50 mean"
            );
        }
    }

    #[test]
    fn direct_scan_and_fetch_match_full_scan_bit_for_bit_and_exclude_ineligible() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = crate::store::open(&t.path().join("direct_parity.db"), true).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let tx = c.unchecked_transaction().unwrap();
        for i in 1..=120i64 {
            let kind_u8 = u8::from(i > 100);
            let kname = if kind_u8 == 1 { "record" } else { "chunk" };
            let id = if kind_u8 == 1 { i - 100 } else { i };
            let v1 = deterministic_vec("m1", &format!("v1-{i}"), DIM);
            let v2 = deterministic_vec("m2", &format!("v2-{i}"), DIM);
            let sig = format!("sig-{i}");
            let sig2 = if i % 29 == 0 {
                format!("stale-{i}")
            } else {
                sig.clone()
            };
            tx.execute(
                "INSERT INTO embeddings VALUES('m1',?1,?2,?3,?4)",
                params![kname, id, sig, quantize(&v1)],
            )
            .unwrap();
            if i % 37 != 0 {
                tx.execute(
                    "INSERT INTO embeddings VALUES('m2',?1,?2,?3,?4)",
                    params![kname, id, sig2, quantize(&v2)],
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();

        let qvecs = vec![
            deterministic_vec("m1", "q-1", DIM),
            deterministic_vec("m2", "q-2", DIM),
        ];
        let mats = vec![matrix(&c, "m1").unwrap(), matrix(&c, "m2").unwrap()];
        let recipes = vec![
            (PathBuf::from("m1"), "m1".to_string(), "{}".to_string()),
            (PathBuf::from("m2"), "m2".to_string(), "{}".to_string()),
        ];
        let weights = [0.6, 0.4];
        let eligible_chunks: HashSet<i64> = [2, 5, 11, 29, 37, 42, 77, 99].into_iter().collect();
        let eligible_records: HashSet<i64> = [3, 15].into_iter().collect();
        let keep = |kind: u8, id: i64| match kind {
            1 => eligible_records.contains(&id),
            _ => eligible_chunks.contains(&id),
        };
        let mut eligible_keys: Vec<(u8, i64)> = eligible_chunks
            .iter()
            .map(|&id| (0, id))
            .chain(eligible_records.iter().map(|&id| (1, id)))
            .collect();
        eligible_keys.push((0, 9999)); // non-existent key must be safely ignored
        eligible_keys.sort();
        eligible_keys.dedup();

        let full = Dense::scan_weighted(&mats, &qvecs, None, keep, &weights);
        let direct = Dense::direct_scan_weighted(&mats, &qvecs, None, &eligible_keys, &weights);
        let fetched =
            Dense::direct_fetch_weighted(&c, &recipes, &qvecs, eligible_keys.clone(), &weights)
                .unwrap();

        // Empty eligible set produces zero keys and zero top hits.
        let empty = Dense::direct_scan_weighted(&mats, &qvecs, None, &[], &weights);
        assert!(empty.top(10).is_empty());
        assert!(empty.meta.keys().is_empty());

        // Exact parity on top-k and every eligible key's score/cosine/signature.
        assert_eq!(full.top(20), direct.top(20));
        assert_eq!(full.top(20), fetched.top(20));
        for &k in &eligible_keys {
            let f = full.get(&k);
            let d = direct.get(&k);
            let h = fetched.get(&k);
            assert_eq!(f.is_some(), d.is_some(), "presence mismatch on {k:?}");
            assert_eq!(f.is_some(), h.is_some(), "fetch presence mismatch on {k:?}");
            if let (Some((zf, cf, sf)), Some((zd, cd, sd)), Some((zh, ch, sh))) = (f, d, h) {
                assert_eq!(sf, sd);
                assert_eq!(sf, sh);
                assert_eq!(zf.to_bits(), zd.to_bits(), "z mismatch on {k:?}");
                assert_eq!(cf.to_bits(), cd.to_bits(), "cos mismatch on {k:?}");
                assert_eq!(zf.to_bits(), zh.to_bits(), "fetch z mismatch on {k:?}");
                assert_eq!(cf.to_bits(), ch.to_bits(), "fetch cos mismatch on {k:?}");
            }
        }
        // Ineligible rows are absent from both direct results.
        assert!(direct.get(&(0, 1)).is_none());
        assert!(fetched.get(&(0, 1)).is_none());
        assert!(!direct.meta.keys().contains(&(0, 1)));
        assert!(!fetched.meta.keys().contains(&(0, 1)));
    }

    /// The previous `blend_weighted`, after the NaN passes its callers ran, kept as the reference for the fused one.
    fn blend_reference(
        mut cos: Vec<Vec<f32>>,
        len: usize,
        z_weights: &[f64],
        ok: &[bool],
    ) -> (Vec<f32>, Vec<f32>) {
        for v in &mut cos {
            for (c, ok) in v.iter_mut().zip(ok) {
                if !ok {
                    *c = f32::NAN;
                }
            }
        }
        let mut z = vec![0.0f64; len];
        let mut mean_cos = vec![0.0f64; len];
        let inv_models = 1.0 / cos.len().max(1) as f64;
        for (mi, per_model) in cos.iter().enumerate() {
            let w = z_weights.get(mi).copied().unwrap_or(inv_models);
            if w == 0.0 {
                for ((zi, ci), &c) in z.iter_mut().zip(&mut mean_cos).zip(per_model) {
                    if c.is_nan() {
                        *zi = f64::NAN;
                    }
                    *ci += c as f64 * inv_models;
                }
                continue;
            }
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
                *zi += (c as f64 - mean) / sd * w;
                *ci += c as f64 * inv_models;
            }
        }
        (
            z.into_iter().map(|v| v as f32).collect(),
            mean_cos.into_iter().map(|v| v as f32).collect(),
        )
    }

    #[test]
    fn fused_blend_matches_the_multi_pass_reference_bit_for_bit() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |m: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % m
        };
        for round in 0..400 {
            let models = next(5) as usize; // 0 and more than MAX_MODELS included
            let len = [0, 1, 2, 7, 300][next(5) as usize];
            let cos: Vec<Vec<f32>> = (0..models)
                .map(|_| {
                    let constant = next(8) == 0;
                    (0..len)
                        .map(|_| match next(10) {
                            0 => f32::NAN,
                            1 => -0.0,
                            _ if constant => 0.5,
                            _ => next(2_000_001) as f32 / 1_000_000.0 - 1.0,
                        })
                        .collect()
                })
                .collect();
            // Sometimes a zero weight, sometimes fewer weights than models.
            let weights: Vec<f64> = (0..next(models as u64 + 1))
                .map(|_| next(4) as f64 * 0.31)
                .collect();
            let ok: Vec<bool> = (0..len).map(|_| next(6) != 0).collect();
            let all = vec![true; len];
            let meta = || {
                DenseMeta::Owned(Box::new(OwnedMeta {
                    keys: (0..len).map(|i| (0, i as i64)).collect(),
                    sigs: vec!["".into(); len],
                }))
            };
            for (got, mask) in [
                (Dense::blend_weighted(meta(), cos.clone(), &weights), &all),
                (Dense::blend_rows(meta(), cos.clone(), &weights, &ok), &ok),
            ] {
                let (z, mean_cos) = blend_reference(cos.clone(), len, &weights, mask);
                assert_eq!((got.z.len(), got.cos.len()), (len, len));
                for (a, b) in got.z.iter().zip(&z).chain(got.cos.iter().zip(&mean_cos)) {
                    assert!(
                        a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()),
                        "round {round}: {a} != {b}"
                    );
                }
            }
        }
    }

    /// Rows of `m0` with gaps, a signature mismatch and unsorted keys: the cursor walk finds what binary searches find.
    #[test]
    fn direct_scan_matches_the_full_scan_across_gaps_mismatches_and_unsorted_input() {
        let dim = 8;
        let vector = |seed: i64| deterministic_vec("m", &seed.to_string(), dim);
        let build = |ids: &[i64], salt: i64| {
            let mut m = Matrix {
                dim,
                keys: Vec::new(),
                sigs: SigStore::default(),
                scale: Vec::new(),
                q: Vec::new(),
            };
            for &id in ids {
                let v: Vec<f64> = vector(id * 7 + salt).iter().map(|&x| x as f64).collect();
                let blob = quantize(&v);
                m.keys.push((u8::from(id > 400), id));
                m.sigs.push(&if salt != 0 && id % 17 == 0 {
                    "other".to_string()
                } else {
                    format!("s{id}")
                });
                m.scale
                    .push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                m.q.extend_from_slice(blob_i8(&blob));
            }
            Arc::new(m)
        };
        let ids0: Vec<i64> = (0..500).collect();
        // Holes longer than the linear probe, so the search falls back to bisection.
        let ids1: Vec<i64> = (0..500).filter(|i| i % 3 != 0 && i / 40 != 4).collect();
        let mats = [build(&ids0, 0), build(&ids1, 1)];
        assert!(mats.iter().all(|m| m.keys_sorted()));
        let qvecs = [vector(-1), vector(-2)];
        let weights = [0.7, 0.3];
        for step in [1, 2, 9, 31, 120] {
            let wanted = |id: i64| id % step == 0;
            let mut keys: Vec<(u8, i64)> = (0..520)
                .filter(|&id| wanted(id))
                .map(|id| (u8::from(id > 400), id))
                .collect();
            let full = Dense::scan_weighted(&mats, &qvecs, None, |_, id| wanted(id), &weights);
            for reversed in [false, true] {
                if reversed {
                    keys.reverse(); // no cursor, still every row
                }
                let direct = Dense::direct_scan_weighted(&mats, &qvecs, None, &keys, &weights);
                for (i, key) in direct.meta.keys().iter().enumerate() {
                    let want = full.get(key);
                    let got = (!direct.z[i].is_nan())
                        .then(|| (direct.z[i] as f64, direct.cos[i] as f64, direct.meta.sig(i)));
                    if reversed {
                        // Another row order rounds the sums differently; the rows themselves are the same.
                        assert_eq!(got.map(|g| (g.1, g.2)), want.map(|w| (w.1, w.2)), "{key:?}");
                    } else {
                        assert_eq!(got, want, "{key:?} step {step}");
                    }
                }
            }
        }
    }

    #[test]
    fn batch_row_score_kernels_match_scalar_bit_exact() {
        let mut state = 0x517c_c1b7_2722_0a95u64;
        let mut rnd_i8 = || -> i8 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 56) as i8
        };

        let mut kernels: Vec<(&str, BatchRowScoreFn)> = vec![
            ("dispatched", batch_row_score_kernel()),
            ("scalar", score_contiguous_rows_scalar),
        ];
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                kernels.push(("avx2", score_contiguous_rows_avx2_dispatch));
            }
            if std::arch::is_x86_feature_detected!("avxvnni") {
                kernels.push(("avxvnni", score_contiguous_rows_vnni_dispatch));
            }
            if has_avx512vnni() {
                kernels.push(("avx512vnni", score_contiguous_rows_avx512vnni_dispatch));
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            kernels.push(("neon", score_contiguous_rows_neon_dispatch));
            if std::arch::is_aarch64_feature_detected!("dotprod") {
                kernels.push(("dotprod", score_contiguous_rows_dotprod_dispatch));
            }
        }

        // Empty matrix (`rows == 0, dim == 0`) with non-empty `qi` must safely no-op.
        let qi_empty_mat = vec![1i8; 384];
        for (name, kernel) in &kernels {
            let mut got = Vec::new();
            kernel(&[], 0, &[], &qi_empty_mat, 1.0, &mut got, &[]);
            assert!(got.is_empty(), "empty matrix failed for {name}");
        }

        for &dim in &[0usize, 1, 15, 16, 31, 32, 33, 63, 64, 65, 96, 128, 384, 768] {
            for &rows in &[0usize, 1, 3, 4, 7, 13] {
                let q: Vec<i8> = (0..rows * dim).map(|_| rnd_i8()).collect();
                let qi: Vec<i8> = (0..dim).map(|_| rnd_i8()).collect();
                let scales: Vec<f32> = (0..rows).map(|r| 0.005 + (r as f32) * 0.0003).collect();
                let valid: Vec<bool> = (0..rows).map(|r| r % 5 != 2).collect();
                let q_scale = 0.0079f32;

                let mut expected = vec![f32::NAN; rows];
                score_contiguous_rows_scalar(&q, dim, &scales, &qi, q_scale, &mut expected, &valid);

                for (name, kernel) in &kernels {
                    let mut got = vec![f32::NAN; rows];
                    kernel(&q, dim, &scales, &qi, q_scale, &mut got, &valid);
                    for r in 0..rows {
                        assert_eq!(
                            got[r].to_bits(),
                            expected[r].to_bits(),
                            "batch mismatch for {name} dim={dim} rows={rows} row={r}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn int8_corpus_rejects_non_finite_rows() {
        let err = Int8Corpus::new(&[[1.0_f32, f32::NAN, 0.0, 0.0]])
            .err()
            .unwrap();
        assert!(err.to_string().contains("not finite"), "{err}");
    }
}
