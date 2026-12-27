//! Distances between two vectors, computed in the operation order of Lucene's Panama kernels
//! (`PanamaVectorUtilSupport`) so that scores are equal to the reference's bit for bit.

pub mod simd;

/// Asks the processor to start loading `values` into its caches, so that reading them soon after
/// waits less. A hint only: it changes no result.
#[inline(always)]
pub fn prefetch<T>(values: &[T]) {
    #[cfg(target_arch = "x86_64")]
    if let Some(sse) = pulp::core_arch::x86::Sse::try_new() {
        let start = values.as_ptr().cast::<i8>();
        for offset in (0..size_of_val(values)).step_by(64) {
            sse._mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(start.wrapping_add(offset));
        }
    }
}

/// The dot product of two int8 vectors.
#[inline(always)]
pub fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    a.iter().zip(b).map(|(x, y)| i32::from(*x) * i32::from(*y)).sum()
}

/// The squared distance of two int8 vectors.
#[inline(always)]
pub fn square_distance_i8(a: &[i8], b: &[i8]) -> i32 {
    a.iter().zip(b).map(|(x, y)| (i32::from(*x) - i32::from(*y)).pow(2)).sum()
}

/// The number of bits that differ between two packed bit vectors.
#[inline(always)]
pub fn hamming(a: &[u8], b: &[u8]) -> u32 {
    a.iter().zip(b).map(|(x, y)| (x ^ y).count_ones()).sum()
}

#[inline(always)]
fn dot_step(x: f32, y: f32, sum: f32) -> f32 {
    x.mul_add(y, sum)
}

#[inline(always)]
fn square_distance_step(x: f32, y: f32, sum: f32) -> f32 {
    let difference = x - y;
    difference.mul_add(difference, sum)
}

/// Sums `step` over the elements as the reference does on a CPU with `L` float lanes: vectors
/// longer than two registers, or any with a full one if `U` is 1, go through `U` accumulators of `L` lanes (four, two in the
/// cosine kernel, or one when it scores vectors in bulk), a vector tail into the first accumulator, a pairwise reduction of the
/// accumulators, `reduce` over the lanes, and then the scalar tail.
#[inline(always)]
fn accumulate<const L: usize, const U: usize>(
    a: &[f32],
    b: &[f32],
    step: impl Fn(f32, f32, f32) -> f32,
    reduce: impl Fn([f32; L]) -> f32,
) -> f32 {
    let vectorized = if U == 1 || a.len() > 2 * L { a.len() - a.len() % L } else { 0 };
    let (Some((body_a, tail_a)), Some((body_b, tail_b))) = (a.split_at_checked(vectorized), b.split_at_checked(vectorized)) else {
        return f32::NAN;
    };
    let mut sums = [[0.0_f32; L]; U];
    let add = |sums: &mut [f32; L], x: &[f32], y: &[f32]| sums.iter_mut().zip(x).zip(y).for_each(|((sum, x), y)| *sum = step(*x, *y, *sum));
    let (unrolled_a, unrolled_b) = (body_a.chunks_exact(U * L), body_b.chunks_exact(U * L));
    let rest = unrolled_a.remainder().chunks_exact(L).zip(unrolled_b.remainder().chunks_exact(L));
    for (x, y) in unrolled_a.zip(unrolled_b) {
        sums.iter_mut().zip(x.chunks_exact(L).zip(y.chunks_exact(L))).for_each(|(sums, (x, y))| add(sums, x, y));
    }
    if let Some(first) = sums.first_mut() {
        rest.for_each(|(x, y)| add(first, x, y));
    }
    let lane = |lane: usize| sums.chunks(2).map(|pair| pair.iter().filter_map(|sums| sums.get(lane)).sum::<f32>()).sum::<f32>();
    let body = reduce(std::array::from_fn(lane));
    tail_a.iter().zip(tail_b).fold(body, |sum, (x, y)| step(*x, *y, sum))
}

/// What [`accumulate`] gives for each of `N` vectors `a` of the same length with `b`, summed
/// together so that the processor adds up `N` times as many accumulators at once, each in the
/// order of [`accumulate`]. `None` when the vectors `a` differ in length. A single vector goes
/// through `accumulate`, which compiles to faster code for one.
#[inline(always)]
fn accumulate_many<const L: usize, const U: usize, const N: usize>(
    a: [&[f32]; N],
    b: &[f32],
    step: impl Fn(f32, f32, f32) -> f32,
    reduce: impl Fn([f32; L]) -> f32,
) -> Option<[f32; N]> {
    let length = a.first().map_or(0, |a| a.len());
    if a.iter().any(|a| a.len() != length) {
        return None;
    }
    let vectorized = if U == 1 || length > 2 * L { length - length % L } else { 0 };
    let Some((body_b, tail_b)) = b.split_at_checked(vectorized) else {
        return Some([f32::NAN; N]);
    };
    let split = a.map(|a| a.split_at(vectorized));
    let registers_a = split.map(|(body, _)| body.as_chunks::<L>().0);
    let registers_b = body_b.as_chunks::<L>().0;
    let (unrolled_b, rest_b) = registers_b.split_at(registers_b.len() - registers_b.len() % U);
    let mut sums = [[[0.0_f32; L]; U]; N];
    let add =
        |sums: &mut [f32; L], x: &[f32; L], y: &[f32; L]| sums.iter_mut().zip(x).zip(y).for_each(|((sum, x), y)| *sum = step(*x, *y, *sum));
    for (chunk, ys) in unrolled_b.chunks_exact(U).enumerate() {
        // A copy, so that the registers of `b` are read once for all vectors `a`.
        let mut copy = [[0.0_f32; L]; U];
        copy.iter_mut().zip(ys).for_each(|(copy, y)| *copy = *y);
        let ys = copy;
        for (sums, registers) in sums.iter_mut().zip(&registers_a) {
            let xs = registers.get(chunk * U..chunk * U + U).unwrap_or_default();
            sums.iter_mut().zip(xs).zip(&ys).for_each(|((sums, x), y)| add(sums, x, y));
        }
    }
    for (sums, registers) in sums.iter_mut().zip(&registers_a) {
        if let Some(first) = sums.first_mut() {
            registers.get(unrolled_b.len()..).unwrap_or_default().iter().zip(rest_b).for_each(|(x, y)| add(first, x, y));
        }
    }
    let mut totals = [0.0_f32; N];
    for ((total, sums), (_, tail_a)) in totals.iter_mut().zip(&sums).zip(&split) {
        let mut lanes = [0.0_f32; L];
        for (lane, sum) in lanes.iter_mut().enumerate() {
            *sum = sums.chunks(2).map(|pair| pair.iter().filter_map(|sums| sums.get(lane)).sum::<f32>()).sum::<f32>();
        }
        let body = reduce(lanes);
        *total = tail_a.iter().zip(tail_b).fold(body, |sum, (x, y)| step(*x, *y, sum));
    }
    Some(totals)
}

#[inline(always)]
fn in_order<const L: usize>(lanes: [f32; L]) -> f32 {
    lanes.into_iter().fold(0.0, |sum, lane| sum + lane)
}

/// How the JVM compiles the sum of the lanes for NEON (`reduce_add4F_neon`).
#[inline(always)]
fn in_pairs([a, b, c, d]: [f32; 4]) -> f32 {
    (a + b) + (c + d)
}

/// A code per value of a vector, the value range from `min` to `max` mapped on 0 to 127, and the
/// correction for dot products of the codes. Lucene sums that by lane where registers have 8 lanes
/// or more (`PanamaVectorUtilSupport.minMaxScalarQuantize`).
#[inline(always)]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::as_conversions,
    reason = "a code is a rounded value from 0 to 127"
)]
fn quantize<const L: usize>(vector: &[f32], min: f32, max: f32) -> (Vec<u8>, f32) {
    let (alpha, scale) = ((max - min) / 127.0, 127.0 / (max - min));
    let by_lane = vector.chunks_exact(if L < 8 { usize::MAX } else { L });
    let tail = by_lane.remainder();
    let (mut sums, mut codes) = ([0.0_f32; L], Vec::with_capacity(vector.len()));
    for values in by_lane {
        let mut own = [0_u8; L];
        for ((value, sum), code) in values.iter().zip(&mut sums).zip(&mut own) {
            let rounded = (value.min(max).max(min) - min).mul_add(scale, 0.5) as i32;
            let restored = rounded as f32 * alpha;
            *sum = (value - min / 2.0).mul_add(min, (value - min - restored).mul_add(restored, *sum));
            *code = rounded as u8;
        }
        codes.extend(own);
    }
    let mut correction = 0.0;
    for value in tail {
        let rounded = (scale * (value.min(max).max(min) - min) + 0.5).floor();
        let restored = rounded * alpha;
        correction += min * (value - min / 2.0) + (value - min - restored) * restored;
        codes.push(rounded as u8);
    }
    (codes, in_order(sums) + correction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::vector::coarse::lanes;

    /// The kernels without vector instructions, with the lane count the CPU makes `simd` use.
    fn scalar(a: &[f32], b: &[f32], step: fn(f32, f32, f32) -> f32) -> f32 {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx512f") {
            return accumulate::<16, 4>(a, b, step, in_order);
        } else if std::arch::is_x86_feature_detected!("avx2") {
            return accumulate::<8, 4>(a, b, step, in_order);
        }
        simd::without_avx::<4>(*simd::SVE, a, b, step)
    }

    fn vector(seed: u32, length: usize) -> Vec<f32> {
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f32::from(u16::try_from(state >> 16).unwrap()) / 65_536.0 - 0.5
        };
        (0..length).map(|_| next()).collect()
    }

    #[rstest::rstest]
    fn the_simd_kernels_return_what_the_scalar_kernels_return(#[values(0, 1, 2, 7, 8, 16, 17, 31, 33, 64, 100, 257, 1536)] length: usize) {
        let (a, b) = (vector(1, length), vector(2, length));
        assert_eq!(simd::dot(&a, &b).to_bits(), scalar(&a, &b, dot_step).to_bits());
        assert_eq!(simd::square_distance(&a, &b).to_bits(), scalar(&a, &b, square_distance_step).to_bits());
    }

    /// Several vectors at once sum each as it is summed alone, on every register width, and
    /// vectors that differ in length are not summed at once.
    #[rstest::rstest]
    fn vectors_summed_at_once_sum_as_each_alone(
        #[values(None, Some(16), Some(32), Some(64))] sve: Option<usize>,
        #[values(0, 1, 7, 16, 17, 33, 40, 100, 257, 768, 1536)] length: usize,
    ) {
        let (a, b, c, row) = (vector(5, length), vector(6, length), vector(7, length), vector(8, length));
        let alone = |a: &[f32]| simd::without_avx::<2>(sve, a, &row, dot_step).to_bits();
        let at_once = simd::many_without_avx::<2, 3>(sve, [&a, &b, &c], &row, dot_step).unwrap();
        assert_eq!(at_once.map(f32::to_bits), [alone(&a), alone(&b), alone(&c)]);
        let three = |a: &[f32], b: &[f32], c: &[f32]| [simd::cosine_dot(a, &row), simd::cosine_dot(b, &row), simd::cosine_dot(c, &row)];
        assert_eq!(simd::cosine_dots([&a, &b, &c], &row).unwrap().map(f32::to_bits), three(&a, &b, &c).map(f32::to_bits));
        let dots = [simd::dot(&a, &row), simd::dot(&b, &row)].map(f32::to_bits);
        assert_eq!(simd::dots([&a, &b], &row).unwrap().map(f32::to_bits), dots);
        let distances = [simd::square_distance(&a, &row), simd::square_distance(&c, &row)].map(f32::to_bits);
        assert_eq!(simd::square_distances([&a, &c], &row).unwrap().map(f32::to_bits), distances);
        if length > 0 {
            assert_eq!(simd::cosine_dots([&a, &row[..length / 2]], &row), None);
        }
    }

    #[test]
    fn short_vectors_are_summed_in_order() {
        assert_eq!(simd::dot(&[0.6, 0.8], &[0.0, 1.0]), 0.8);
        let expected = 0.1_f32.mul_add(0.1, (0.9_f32 - 1.0) * (0.9 - 1.0));
        assert_eq!(simd::square_distance(&[0.9, 0.1], &[1.0, 0.0]).to_bits(), expected.to_bits());
    }

    #[rstest::rstest]
    fn each_register_width_sums_as_lucene_does(
        #[values(None, Some(16), Some(32), Some(64))] sve: Option<usize>,
        #[values(17, 33, 40, 100, 257, 1536)] length: usize,
    ) {
        let (a, b) = (vector(3, length), vector(4, length));
        let lanes = sve.unwrap_or(16) / 4;
        let body = match (lanes, lucene_dot::<4>(&a, &b)) {
            _ if length <= 2 * lanes => 0.0,
            (4, [a, b, c, d]) if sve.is_none() && cfg!(target_arch = "aarch64") => (a + b) + (c + d),
            (4, in_order) => in_order.iter().sum(),
            (8, _) => lucene_dot::<8>(&a, &b).iter().sum(),
            _ => lucene_dot::<16>(&a, &b).iter().sum(),
        };
        let tail = if length <= 2 * lanes { 0 } else { length - length % lanes };
        let expected: f32 = (tail..length).fold(body, |sum, at| a[at].mul_add(b[at], sum));
        assert_eq!(simd::without_avx::<4>(sve, &a, &b, dot_step).to_bits(), expected.to_bits());
    }

    /// `MemorySegmentBulkVectorOps`: one accumulator, whatever the length.
    #[test]
    fn bulk_kernels_sum_every_register_into_one() {
        let (a, b) = (vector(3, 21), vector(4, 21));
        let lane = |lane: usize| a[8 + lane].mul_add(b[8 + lane], a[lane].mul_add(b[lane], 0.0));
        let expected = (16..21).fold((0..8).map(lane).sum::<f32>(), |sum, at| a[at].mul_add(b[at], sum));
        assert_eq!(accumulate::<8, 1>(&a, &b, dot_step, in_order).to_bits(), expected.to_bits());
    }

    /// The lanes after Lucene's `dotProductBody` written out: blocks of four registers into four
    /// accumulators, the remaining registers into the first.
    fn lucene_dot<const L: usize>(a: &[f32], b: &[f32]) -> [f32; L] {
        let mut sums = [[0.0_f32; L]; 4];
        for register in 0..a.len() / L {
            let accumulator = if register < a.len() / (4 * L) * 4 { register % 4 } else { 0 };
            for (lane, sum) in sums[accumulator].iter_mut().enumerate() {
                let at = register * L + lane;
                *sum = a[at].mul_add(b[at], *sum);
            }
        }
        std::array::from_fn(|lane| (sums[0][lane] + sums[1][lane]) + (sums[2][lane] + sums[3][lane]))
    }

    /// The SIMD integer kernels count as the scalar ones, at every length around the 64 bytes of a
    /// step and at the extremes, where a product or a difference is largest.
    #[rstest::rstest]
    fn integer_kernels_count_as_the_scalar_ones(#[values(0, 1, 15, 16, 63, 64, 65, 127, 128, 300, 767, 768, 1000)] len: usize) {
        let bytes = |seed| -> Vec<i8> { vector(seed, len).iter().map(|value| (value * 255.0) as i8).collect() };
        let cases =
            [(bytes(1), bytes(2)), (vec![-128; len], vec![-128; len]), (vec![-128; len], vec![127; len]), (vec![127; len], vec![127; len])];
        for (a, b) in &cases {
            assert_eq!(simd::dot_i8(a, b), dot_i8(a, b));
            assert_eq!(simd::square_distance_i8(a, b), square_distance_i8(a, b));
        }
        let shorter = &cases[0].1[..len / 2];
        assert_eq!(simd::dot_i8(&cases[0].0, shorter), dot_i8(&cases[0].0, shorter));
        assert_eq!(simd::square_distance_i8(&cases[0].0, shorter), square_distance_i8(&cases[0].0, shorter));
    }

    /// The kernel of coarse forms, which never hold -128, counts as the scalar one, also where
    /// two products are largest.
    #[rstest::rstest]
    fn the_coarse_kernel_counts_as_the_scalar_one(#[values(0, 1, 31, 32, 127, 128, 129, 300, 767, 768, 1000)] len: usize) {
        let bytes = |seed| -> Vec<i8> { vector(seed, len).iter().map(|value| (value * 254.0) as i8).collect() };
        let cases =
            [(bytes(1), bytes(2)), (vec![-127; len], vec![-127; len]), (vec![-127; len], vec![127; len]), (vec![127; len], vec![127; len])];
        for (a, b) in &cases {
            assert_eq!(simd::dot_coarse(&lanes(a), &lanes(b)), dot_i8(a, b));
        }
    }

    #[test]
    fn integer_kernels_count_exactly() {
        assert_eq!(dot_i8(&[1, -2, 127], &[3, 4, 127]), 3 - 8 + 16129);
        assert_eq!(square_distance_i8(&[-128, 0], &[127, 1]), 255 * 255 + 1);
        assert_eq!(hamming(&[0b1000_0000, 0xFF], &[0b1000_0001, 0x00]), 9);
        let bytes = |seed| -> Vec<i8> { vector(seed, 300).iter().map(|value| (value * 255.0) as i8).collect() };
        let (a, b) = (bytes(5), bytes(6));
        assert_eq!(simd::dot_i8(&a, &b), dot_i8(&a, &b));
        assert_eq!(simd::square_distance_i8(&a, &b), square_distance_i8(&a, &b));
        let unsigned = |vector: &[i8]| -> Vec<u8> { vector.iter().map(|value| value.cast_unsigned()).collect() };
        assert_eq!(simd::hamming(&unsigned(&a), &unsigned(&b)), hamming(&unsigned(&a), &unsigned(&b)));
    }
}
