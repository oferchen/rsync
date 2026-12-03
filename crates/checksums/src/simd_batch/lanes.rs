//! Lane transfer between vectors and arrays for the batch hash kernels.
//!
//! Each kernel keeps one MD4/MD5 state word per lane. These helpers move those
//! words with register intrinsics only, so the kernels need no raw-pointer
//! loads or stores. Lane order is covered by the kernels' digest parity
//! tests against the scalar implementations.

#[cfg(target_arch = "aarch64")]
use std::arch::aarch64::{uint32x4_t, vdupq_n_u32, vgetq_lane_u32, vsetq_lane_u32};
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    __m128i, __m256i, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm256_extract_epi32,
};

/// Returns the four 32-bit lanes of `v`, lane 0 first.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "sse2")]
pub(crate) fn lanes_x4(v: __m128i) -> [u32; 4] {
    [
        _mm_cvtsi128_si32(v) as u32,
        _mm_cvtsi128_si32(_mm_shuffle_epi32::<0b01>(v)) as u32,
        _mm_cvtsi128_si32(_mm_shuffle_epi32::<0b10>(v)) as u32,
        _mm_cvtsi128_si32(_mm_shuffle_epi32::<0b11>(v)) as u32,
    ]
}

/// Returns the eight 32-bit lanes of `v`, lane 0 first.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
pub(crate) fn lanes_x8(v: __m256i) -> [u32; 8] {
    [
        _mm256_extract_epi32::<0>(v) as u32,
        _mm256_extract_epi32::<1>(v) as u32,
        _mm256_extract_epi32::<2>(v) as u32,
        _mm256_extract_epi32::<3>(v) as u32,
        _mm256_extract_epi32::<4>(v) as u32,
        _mm256_extract_epi32::<5>(v) as u32,
        _mm256_extract_epi32::<6>(v) as u32,
        _mm256_extract_epi32::<7>(v) as u32,
    ]
}

/// Returns the four lanes of `v`, lane 0 first.
#[cfg(target_arch = "aarch64")]
#[inline]
#[target_feature(enable = "neon")]
pub(crate) fn lanes_u32x4(v: uint32x4_t) -> [u32; 4] {
    [
        vgetq_lane_u32::<0>(v),
        vgetq_lane_u32::<1>(v),
        vgetq_lane_u32::<2>(v),
        vgetq_lane_u32::<3>(v),
    ]
}

/// Builds a vector whose lane `i` is `lanes[i]`.
#[cfg(target_arch = "aarch64")]
#[inline]
#[target_feature(enable = "neon")]
pub(crate) fn u32x4_from(lanes: [u32; 4]) -> uint32x4_t {
    let v = vdupq_n_u32(lanes[0]);
    let v = vsetq_lane_u32::<1>(lanes[1], v);
    let v = vsetq_lane_u32::<2>(lanes[2], v);
    vsetq_lane_u32::<3>(lanes[3], v)
}
