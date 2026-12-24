//! Tests of how well the graph of a field finds the nearest vectors.

use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rstest::rstest;

use super::*;
use crate::definition::Quantization;
use crate::engine::vector::schema::GraphOptions;

const DIMENSIONS: usize = 768;
const QUERIES: usize = 100;
/// `numCandidates` and `limit` of the searches.
const CANDIDATES: usize = 100;
const LIMIT: usize = 10;

#[rstest]
#[case::less_than_a_segment(5_000, 1)]
#[case::two_segments(20_000, 2)]
#[case::at_most_a_tier(1_000_000, SEGMENTS_PER_TIER)]
fn a_walk_is_as_wide_as_those_of_the_segments_lucene_would_have(#[case] rows: usize, #[case] segments: usize) {
    assert_eq!(Rows::<f32>::new(DIMENSIONS, 0, &field()).segments(rows), segments);
}

#[test]
#[ignore = "takes minutes in a debug build; run in release"]
fn the_graph_finds_as_many_of_the_nearest_of_20k_uniform_random_vectors_as_lucene() {
    let (recall, per_query) = recall(20_000);
    eprintln!("20k: mean recall@{LIMIT} {recall:.3}, {per_query:?} per query");
    assert!(recall >= 0.4, "mean recall@{LIMIT} {recall}");
}

/// Java mongot finds 0.397 of them on such vectors.
#[test]
#[ignore = "takes minutes in a debug build; run in release"]
fn the_graph_finds_as_many_of_the_nearest_of_100k_uniform_random_vectors_as_lucene() {
    let (recall, per_query) = recall(100_000);
    eprintln!("100k: mean recall@{LIMIT} {recall:.3}, {per_query:?} per query");
    assert!(recall >= 0.4, "mean recall@{LIMIT} {recall}");
}

fn field() -> Field {
    Field {
        path: "v".into(),
        dimensions: DIMENSIONS,
        similarity: VectorSimilarity::Cosine,
        quantization: Quantization::None,
        graph: Some(GraphOptions { links: 16, build_beam: 100 }),
        nested: false,
        of_text: false,
    }
}

/// The mean recall of the `LIMIT` best of the `CANDIDATES` that the graph finds over `count`
/// random vectors, and the time of a search. A hit counts when it scores at least the exact
/// `LIMIT`th.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a ratio of small counts")]
fn recall(count: usize) -> (f64, Duration) {
    let mut random = StdRng::seed_from_u64(7);
    let mut vector = || (0..DIMENSIONS).map(|_| random.random_range(-1.0..1.0)).collect::<Vec<f32>>();
    let field = field();
    let mut rows = Rows::<f32>::new(DIMENSIONS, 0, &field);
    (0..count).for_each(|serial| rows.push(serial as u64, &vector(), &[], &[]));
    while rows.waits(&field) {
        rows.link(&field);
    }
    let queries: Vec<Vec<f32>> = (0..QUERIES).map(|_| vector()).collect();
    let score = |query: &[f32], row: usize| rows.near(field.similarity, query, (&[], 0.0), f32::norm(query), row, Precision::Full);
    let (mut hits, mut searching) = (0, Duration::ZERO);
    for query in &queries {
        let start = Instant::now();
        let found = rows.nearest(field.similarity, query, CANDIDATES, None).unwrap_or_default();
        searching += start.elapsed();
        let mut exact: Vec<f32> = (0..count).map(|row| score(query, row)).collect();
        exact.sort_unstable_by(|a, b| b.total_cmp(a));
        let tenth = exact.get(LIMIT - 1).copied().unwrap_or_default();
        let mut scores: Vec<f32> = found.iter().map(|near| score(query, index(near.1))).collect();
        scores.sort_unstable_by(|a, b| b.total_cmp(a));
        hits += scores.iter().take(LIMIT).filter(|score| **score >= tenth).count();
    }
    (hits as f64 / (QUERIES * LIMIT) as f64, searching / QUERIES as u32)
}
