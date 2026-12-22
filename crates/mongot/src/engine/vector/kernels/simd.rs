//! The float kernels compiled once per CPU feature level, so that the lane loops of
//! `accumulate` become vector instructions with fused multiply-add.

use std::sync::LazyLock;

use multiversion::multiversion;
use multiversion::target::match_target;

use super::{accumulate, dot_step, in_order, in_pairs, square_distance_step};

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
#[multiversion(targets("x86_64+avx512bw", "x86_64+avx2"))]
pub fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    super::dot_i8(a, b)
}

/// The squared distance of two int8 vectors.
#[multiversion(targets("x86_64+avx512bw", "x86_64+avx2"))]
pub fn square_distance_i8(a: &[i8], b: &[i8]) -> i32 {
    super::square_distance_i8(a, b)
}

/// The number of bits that differ between two packed bit vectors.
#[multiversion(targets("x86_64+avx512bw", "x86_64+avx2+popcnt"))]
pub fn hamming(a: &[u8], b: &[u8]) -> u32 {
    super::hamming(a, b)
}
