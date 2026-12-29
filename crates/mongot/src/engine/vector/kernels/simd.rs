//! The float kernels compiled once per CPU feature level, so that the lane loops of
//! `accumulate` become vector instructions with fused multiply-add.

use std::sync::LazyLock;

use multiversion::multiversion;
use multiversion::target::match_target;

use super::super::coarse::Lane;
use super::{accumulate, accumulate_many, dot_step, in_order, in_pairs, square_distance_step};

/// The bytes of an SVE register, `None` without SVE. The kernel gives every process the width in
/// this file, and the JVM uses all of it (`VM_Version::initialize`).
pub static SVE: LazyLock<Option<usize>> =
    LazyLock::new(|| std::fs::read_to_string("/proc/sys/abi/sve_default_vector_length").ok()?.trim().parse().ok());

/// The JVM adds the lanes of a NEON register in pairs, and those of every other one in order.
#[inline(always)]
pub fn without_avx<const U: usize>(sve: Option<usize>, a: &[f32], b: &[f32], step: impl Fn(f32, f32, f32) -> f32) -> f32 {
    match sve {
        Some(64) => accumulate::<16, U>(a, b, step, in_order),
        Some(32) => accumulate::<8, U>(a, b, step, in_order),
        None if cfg!(target_arch = "aarch64") => accumulate::<4, U>(a, b, step, in_pairs),
        _ => accumulate::<4, U>(a, b, step, in_order),
    }
}

/// [`without_avx`] for several vectors `a` of the same length at once.
#[inline(always)]
pub fn many_without_avx<const U: usize, const N: usize>(
    sve: Option<usize>,
    a: [&[f32]; N],
    b: &[f32],
    step: impl Fn(f32, f32, f32) -> f32,
) -> Option<[f32; N]> {
    match sve {
        Some(64) => accumulate_many::<16, U, N>(a, b, step, in_order),
        Some(32) => accumulate_many::<8, U, N>(a, b, step, in_order),
        None if cfg!(target_arch = "aarch64") => accumulate_many::<4, U, N>(a, b, step, in_pairs),
        _ => accumulate_many::<4, U, N>(a, b, step, in_order),
    }
}

/// One kernel per feature level, each with the float lanes Lucene uses at that level.
/// `cosine_dot` is the dot product as Lucene's cosine kernel sums it, and the `bulk` ones are
/// those that score several vectors at once, for cosine too.
macro_rules! kernels {
    ($($name:ident => $step:ident, $unroll:literal;)+) => {$(
        #[multiversion(targets("x86_64+avx512f+fma", "x86_64+avx2+fma"))]
        pub fn $name(a: &[f32], b: &[f32]) -> f32 {
            match_target! {
                "x86_64+avx512f+fma" => accumulate::<16, $unroll>(a, b, $step, in_order),
                "x86_64+avx2+fma" => accumulate::<8, $unroll>(a, b, $step, in_order),
                _ => without_avx::<$unroll>(*SVE, a, b, $step),
            }
        }
    )+};
}

kernels! {
    dot => dot_step, 4;
    square_distance => square_distance_step, 4;
    cosine_dot => dot_step, 2;
    bulk_dot => dot_step, 1;
    bulk_square_distance => square_distance_step, 1;
}

/// Kernels that give what one of [`kernels!`] gives for each of several vectors `a` of the same
/// length with one `b` (`accumulate_many`), `None` when they differ in length.
macro_rules! many_kernels {
    ($($name:ident => $step:ident, $unroll:literal;)+) => {$(
        #[multiversion(targets("x86_64+avx512f+fma", "x86_64+avx2+fma"))]
        pub fn $name<const N: usize>(a: [&[f32]; N], b: &[f32]) -> Option<[f32; N]> {
            match_target! {
                "x86_64+avx512f+fma" => accumulate_many::<16, $unroll, N>(a, b, $step, in_order),
                "x86_64+avx2+fma" => accumulate_many::<8, $unroll, N>(a, b, $step, in_order),
                _ => many_without_avx::<$unroll, N>(*SVE, a, b, $step),
            }
        }
    )+};
}

many_kernels! {
    dots => dot_step, 4;
    square_distances => square_distance_step, 4;
    cosine_dots => dot_step, 2;
}

/// The codes of a vector and their correction, summed over the lanes that Lucene has.
#[multiversion(targets("x86_64+avx512f+fma", "x86_64+avx2+fma"))]
pub fn quantize(vector: &[f32], min: f32, max: f32) -> (Vec<u8>, f32) {
    match_target! {
        "x86_64+avx512f+fma" => super::quantize::<16>(vector, min, max),
        "x86_64+avx2+fma" => super::quantize::<8>(vector, min, max),
        _ => match *SVE {
            Some(64) => super::quantize::<16>(vector, min, max),
            Some(32) => super::quantize::<8>(vector, min, max),
            _ => super::quantize::<4>(vector, min, max),
        },
    }
}

/// The dot product of two int8 vectors.
pub fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = pulp::x86::V3::try_new() {
        return pulp::Simd::vectorize(simd, || int8::pairs(simd, a, b, |x, y| (x, y), super::dot_i8));
    }
    super::dot_i8(a, b)
}

/// The dot product of two coarse forms (`coarse::Lane`). They never hold -128: with -128 in both at
/// the same place the result is wrong.
pub fn dot_coarse(a: &[Lane], b: &[Lane]) -> i32 {
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = pulp::x86::V3::try_new() {
        return pulp::Simd::vectorize(simd, || int8::coarse_dot(simd, a, b));
    }
    a.iter().zip(b).map(|(a, b)| super::dot_i8(&a.0, &b.0)).sum()
}

/// The squared distance of two int8 vectors.
pub fn square_distance_i8(a: &[i8], b: &[i8]) -> i32 {
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = pulp::x86::V3::try_new() {
        return pulp::Simd::vectorize(simd, || {
            int8::pairs(
                simd,
                a,
                b,
                |x, y| {
                    let difference = simd.avx2._mm256_sub_epi16(x, y);
                    (difference, difference)
                },
                super::square_distance_i8,
            )
        });
    }
    super::square_distance_i8(a, b)
}

/// The integer kernels with AVX2. Each pair of bytes is widened to 16 bits, and `vpmaddwd`
/// multiplies and adds the pairs into 32 bits, which no int8 product or pair can overflow.
#[cfg(target_arch = "x86_64")]
mod int8 {
    use std::arch::x86_64::{__m128i, __m256i};

    use pulp::x86::V3;

    use super::Lane;

    #[inline(always)]
    pub fn pairs(
        simd: V3,
        a: &[i8],
        b: &[i8],
        operands: impl Fn(__m256i, __m256i) -> (__m256i, __m256i),
        rest: fn(&[i8], &[i8]) -> i32,
    ) -> i32 {
        let widen = |bytes: &[i8; 16]| simd.avx2._mm256_cvtepi8_epi16(pulp::cast::<[i8; 16], __m128i>(*bytes));
        let (whole_a, _) = a.as_chunks::<64>();
        let (whole_b, _) = b.as_chunks::<64>();
        let mut sums = [simd.avx._mm256_setzero_si256(); 4];
        for (x, y) in whole_a.iter().zip(whole_b) {
            let (x, y) = (x.as_chunks::<16>().0, y.as_chunks::<16>().0);
            for ((sum, x), y) in sums.iter_mut().zip(x).zip(y) {
                let (x, y) = operands(widen(x), widen(y));
                *sum = simd.avx2._mm256_add_epi32(*sum, simd.avx2._mm256_madd_epi16(x, y));
            }
        }
        let lanes: [i32; 32] = pulp::cast(sums);
        let done = whole_a.len().min(whole_b.len()) * 64;
        let (rest_a, rest_b) = (a.get(done..).unwrap_or_default(), b.get(done..).unwrap_or_default());
        lanes.iter().sum::<i32>() + rest(rest_a, rest_b)
    }

    /// `vpmaddubsw` multiplies the size of one byte by the other byte with the sign of both and
    /// adds pairs into 16 bits, which two products of bytes from -127 to 127 cannot overflow;
    /// `vpmaddwd` with ones adds those pairs into 32 bits.
    #[inline(always)]
    pub fn coarse_dot(simd: V3, a: &[Lane], b: &[Lane]) -> i32 {
        let ones = simd.avx._mm256_set1_epi16(1);
        let add = |sum: __m256i, x: &Lane, y: &Lane| {
            let (x, y) = (pulp::cast::<[i8; 32], __m256i>(x.0), pulp::cast::<[i8; 32], __m256i>(y.0));
            let pairs = simd.avx2._mm256_maddubs_epi16(simd.avx2._mm256_abs_epi8(x), simd.avx2._mm256_sign_epi8(y, x));
            simd.avx2._mm256_add_epi32(sum, simd.avx2._mm256_madd_epi16(pairs, ones))
        };
        let ((whole_a, rest_a), (whole_b, rest_b)) = (a.as_chunks::<4>(), b.as_chunks::<4>());
        let mut sums = [simd.avx._mm256_setzero_si256(); 4];
        for (x, y) in whole_a.iter().zip(whole_b) {
            for (sum, (x, y)) in sums.iter_mut().zip(x.iter().zip(y)) {
                *sum = add(*sum, x, y);
            }
        }
        if let Some(first) = sums.first_mut() {
            *first = rest_a.iter().zip(rest_b).fold(*first, |sum, (x, y)| add(sum, x, y));
        }
        let lanes: [i32; 32] = pulp::cast(sums);
        lanes.iter().sum()
    }
}

/// The number of bits that differ between two packed bit vectors.
#[multiversion(targets("x86_64+avx512bw", "x86_64+avx2+popcnt"))]
pub fn hamming(a: &[u8], b: &[u8]) -> u32 {
    super::hamming(a, b)
}
