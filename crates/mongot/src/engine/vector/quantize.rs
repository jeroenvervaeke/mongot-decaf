//! Lucene's 7-bit scalar quantization of the float vectors of one segment
//! (`util/quantization/ScalarQuantizer.java`), and the scores of quantized vectors.

use serde::{Deserialize, Serialize};

use super::kernels;
use super::value::normalize;
use crate::definition::VectorSimilarity;

/// How many vectors Lucene gathers before it takes their quantiles.
const SCRATCH_SIZE: usize = 20;
/// How many vectors Lucene samples at most.
const SAMPLE_SIZE: usize = 25_000;
const LEVELS: f32 = 127.0;

/// The value range of a segment mapped on the codes 0 to 127.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Quantizer {
    min: f32,
    max: f32,
}

/// A quantized vector with the correction its dot products need.
pub type Quantized = (Vec<u8>, f32);

impl Quantizer {
    /// The quantiles of the vectors of a segment at Lucene's default confidence interval:
    /// the mean of the quantiles of each full group of `SCRATCH_SIZE` vectors.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::as_conversions,
        reason = "the float arithmetic of ScalarQuantizer.fromVectors"
    )]
    pub fn fit(vectors: &[&[f32]], dimensions: usize, similarity: VectorSimilarity) -> Self {
        let confidence = 1.0 - 1.0 / (dimensions + 1) as f32;
        let sample: Vec<&[f32]> = vectors.iter().step_by(vectors.len().div_ceil(SAMPLE_SIZE).max(1)).copied().collect();
        let (mut lower, mut upper, mut groups) = (0.0_f64, 0.0_f64, 0_u32);
        for group in sample.chunks_exact(sample.len().clamp(1, SCRATCH_SIZE)) {
            let mut values: Vec<f32> = group.iter().flat_map(|vector| unit(vector, similarity)).collect();
            values.sort_unstable_by(f32::total_cmp);
            let cut = if values.len() <= 2 { 0 } else { (values.len() as f32 * (1.0 - confidence) / 2.0 + 0.5) as usize };
            lower += f64::from(values.get(cut).copied().unwrap_or_default());
            upper += f64::from(values.iter().rev().nth(cut).copied().unwrap_or_default());
            groups += 1;
        }
        Self { min: lower as f32 / groups.max(1) as f32, max: upper as f32 / groups.max(1) as f32 }
    }

    /// The codes of a vector, and for dot products the correction of `quantizeFloat`.
    pub fn quantize(&self, vector: &[f32], similarity: VectorSimilarity) -> Quantized {
        let (codes, correction) = kernels::simd::quantize(&unit(vector, similarity), self.min, self.max);
        (codes, if similarity == VectorSimilarity::Euclidean { 0.0 } else { correction })
    }

    /// The score of two quantized vectors (`ScalarQuantizedVectorSimilarity`).
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Lucene scales the integer distance in float")]
    pub fn score(&self, similarity: VectorSimilarity, (query, query_correction): &Quantized, codes: &[u8], correction: f32) -> f32 {
        let alpha = (self.max - self.min) / LEVELS;
        let pairs = query.iter().zip(codes).map(|(a, b)| (i32::from(*a), i32::from(*b)));
        match similarity {
            VectorSimilarity::Euclidean => 1.0 / (1.0 + pairs.map(|(a, b)| (a - b).pow(2)).sum::<i32>() as f32 * (alpha * alpha)),
            VectorSimilarity::DotProduct | VectorSimilarity::Cosine => {
                let adjusted = pairs.map(|(a, b)| a * b).sum::<i32>() as f32 * (alpha * alpha) + query_correction + correction;
                ((1.0 + adjusted) / 2.0).max(0.0)
            }
        }
    }
}

/// The vector as Lucene quantizes it: of unit length for cosine.
fn unit(vector: &[f32], similarity: VectorSimilarity) -> Vec<f32> {
    let mut vector = vector.to_vec();
    if similarity == VectorSimilarity::Cosine {
        normalize(&mut vector);
    }
    vector
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_segment_of_one_vector_scores_as_lucene_does() {
        let stored = [0.9, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let quantizer = Quantizer::fit(&[&stored], 8, VectorSimilarity::Euclidean);
        let (codes, correction) = quantizer.quantize(&stored, VectorSimilarity::Euclidean);
        assert_eq!(codes, [127, 14, 0, 0, 0, 0, 0, 0]);
        let query = quantizer.quantize(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], VectorSimilarity::Euclidean);
        let score = quantizer.score(VectorSimilarity::Euclidean, &query, &codes, correction);
        assert_eq!(f64::from(score), 0.990_252_852_439_880_4);
    }

    #[test]
    fn quantiles_cut_the_tails_of_a_group() {
        let vectors: Vec<Vec<f32>> = (0..20_u8).map(|i| vec![f32::from(i); 8]).collect();
        let rows: Vec<&[f32]> = vectors.iter().map(Vec::as_slice).collect();
        let quantizer = Quantizer::fit(&rows, 8, VectorSimilarity::Euclidean);
        assert_eq!((quantizer.min, quantizer.max), (1.0, 18.0));
    }
}
