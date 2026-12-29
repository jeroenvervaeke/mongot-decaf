//! How rows of floats score against a query (`VectorSimilarityFunction.compare`), one query at a
//! time or several at once with the same scores.

use super::element::Element;
use super::kernels::simd;
use crate::definition::VectorSimilarity;

/// A float query vector, with its squared length.
pub struct FloatQuery {
    similarity: VectorSimilarity,
    vector: Vec<f32>,
    norm: f32,
}

impl FloatQuery {
    pub fn new(similarity: VectorSimilarity, vector: &[f32]) -> Self {
        Self { similarity, vector: vector.to_vec(), norm: f32::norm(vector) }
    }

    /// The score of a row with its squared length.
    pub fn score(&self, row: &[f32], row_norm: f32) -> f32 {
        let distance = match self.similarity {
            VectorSimilarity::Euclidean => simd::square_distance(&self.vector, row),
            VectorSimilarity::DotProduct => simd::dot(&self.vector, row),
            VectorSimilarity::Cosine => simd::cosine_dot(&self.vector, row),
        };
        self.finish(distance, row_norm)
    }

    /// What [`Self::score`] gives for each query, computed at once for queries of the same
    /// similarity and length, which keeps more of the processor's arithmetic busy.
    pub fn scores<const N: usize>(queries: [&Self; N], row: &[f32], row_norm: f32) -> [f32; N] {
        let similarity = queries.first().map(|query| query.similarity);
        let vectors = queries.map(|query| query.vector.as_slice());
        let distances = match similarity {
            _ if queries.iter().any(|query| Some(query.similarity) != similarity) => None,
            Some(VectorSimilarity::Euclidean) => simd::square_distances(vectors, row),
            Some(VectorSimilarity::DotProduct) => simd::dots(vectors, row),
            Some(VectorSimilarity::Cosine) => simd::cosine_dots(vectors, row),
            None => None,
        };
        let Some(mut scores) = distances else { return queries.map(|query| query.score(row, row_norm)) };
        scores.iter_mut().zip(queries).for_each(|(score, query)| *score = query.finish(*score, row_norm));
        scores
    }

    /// The score from what the kernel of the similarity gives.
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Lucene narrows the cosine to float")]
    fn finish(&self, distance: f32, row_norm: f32) -> f32 {
        match self.similarity {
            VectorSimilarity::Euclidean => 1.0 / (1.0 + distance),
            VectorSimilarity::DotProduct => unit_interval(distance),
            VectorSimilarity::Cosine => {
                let norms = f64::from(self.norm) * f64::from(row_norm);
                unit_interval((f64::from(distance) / norms.sqrt()) as f32)
            }
        }
    }
}

pub fn unit_interval(similarity: f32) -> f32 {
    ((1.0 + similarity) / 2.0).max(0.0)
}
