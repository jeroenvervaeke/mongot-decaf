//! Tests of how well and how fast the graph of a field finds the nearest vectors.

use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rstest::rstest;

use super::*;
use crate::definition::Quantization;
use crate::engine::load::Running;
use crate::engine::vector::schema::GraphOptions;

const DIMENSIONS: usize = 768;
const QUERIES: usize = 100;
/// `numCandidates` and `limit` of the searches.
const CANDIDATES: usize = 100;
const LIMIT: usize = 10;
/// The clients of the benchmark under load.
const CLIENTS: usize = 32;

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
    let (recall, per_query) = Searched::new(20_000).one_at_a_time();
    eprintln!("20k: mean recall@{LIMIT} {recall:.3}, {per_query:?} per query");
    assert!(recall >= 0.4, "mean recall@{LIMIT} {recall}");
}

/// Java mongot finds 0.397 of them on such vectors, in 1.6 ms per query for one client on 8
/// cores. One query at a time has the threads of the segments to itself.
#[test]
#[ignore = "takes minutes in a debug build; run in release"]
fn the_graph_finds_as_many_of_the_nearest_of_100k_uniform_random_vectors_as_lucene() {
    let (recall, per_query) = Searched::new(100_000).one_at_a_time();
    eprintln!("100k, one query at a time: mean recall@{LIMIT} {recall:.3}, {per_query:?} per query");
    assert!(recall >= 0.42, "mean recall@{LIMIT} {recall}");
}

/// Under load each query walks on one thread, as many queries as there are threads at once.
#[test]
#[ignore = "takes minutes in a debug build; run in release"]
fn the_graph_finds_as_many_of_the_nearest_of_100k_uniform_random_vectors_for_many_clients() {
    let (recall, per_second) = Searched::new(100_000).at_once(CLIENTS);
    eprintln!("100k, {CLIENTS} queries at once: mean recall@{LIMIT} {recall:.3}, {per_second:.0} queries per second");
    assert!(recall >= 0.42, "mean recall@{LIMIT} {recall}");
}

#[rstest]
#[case(0.0039, 1.0)]
#[case(f32::MIN_POSITIVE, 0.0)]
#[case(-2.5, 1e30)]
fn a_coarse_form_keeps_its_scale_and_length(#[case] scale: f32, #[case] norm: f32) {
    let coarse = vec![-127, 0, 5, 127];
    assert_eq!(unpacked(&packed(coarse.clone(), scale, norm)), Some((coarse.as_slice(), scale, norm)));
}

#[test]
fn coarse_forms_are_saved_as_when_their_scales_were_apart() {
    #[derive(Serialize, Deserialize)]
    struct Saved(#[serde(with = "saved_coarse")] Blocks<i8>);
    let former = postcard::to_stdvec(&(Blocks::<i8>::new(DIMENSIONS), Blocks::<f32>::new(1))).unwrap();
    let rows = Rows::<f32>::new(DIMENSIONS, 0, &field());
    assert_eq!(postcard::to_stdvec(&Saved(rows.coarse)).unwrap(), former);
    assert_eq!(postcard::from_bytes::<Saved>(&former).unwrap().0.width(), DIMENSIONS + TAIL);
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

/// Random vectors with their graph, and queries with the exact score of their `LIMIT`th nearest.
struct Searched {
    field: Field,
    rows: Rows<f32>,
    queries: Vec<(Vec<f32>, f32)>,
}

impl Searched {
    fn new(count: usize) -> Self {
        let mut random = StdRng::seed_from_u64(7);
        let mut vector = || (0..DIMENSIONS).map(|_| random.random_range(-1.0..1.0)).collect::<Vec<f32>>();
        let field = field();
        let mut rows = Rows::<f32>::new(DIMENSIONS, 0, &field);
        (0..count).for_each(|serial| rows.push(serial as u64, &vector(), &[], &[]));
        while rows.waits(&field) {
            rows.link(&field);
        }
        let queries: Vec<Vec<f32>> = (0..QUERIES).map(|_| vector()).collect();
        let mut searched = Self { field, rows, queries: Vec::new() };
        searched.queries = queries
            .into_iter()
            .map(|query| {
                let mut exact: Vec<f32> = (0..count).map(|row| searched.score(&query, row)).collect();
                exact.sort_unstable_by(|a, b| b.total_cmp(a));
                let tenth = exact.get(LIMIT - 1).copied().unwrap_or_default();
                (query, tenth)
            })
            .collect();
        searched
    }

    fn score(&self, query: &[f32], row: usize) -> f32 {
        self.rows.near(self.field.similarity, query, (&[], 0.0), f32::norm(query), row, Precision::Full)
    }

    /// The `CANDIDATES` that the graph finds for a query, as a running query of the engine.
    fn search(&self, query: &[f32]) -> Vec<Near> {
        let _running = Running::start();
        self.rows.nearest(self.field.similarity, query, CANDIDATES, None).unwrap_or_default()
    }

    /// How many of the `LIMIT` best of what was found for a query score at least the exact
    /// `LIMIT`th.
    fn hits(&self, (query, tenth): &(Vec<f32>, f32), found: &[Near]) -> usize {
        let mut scores: Vec<f32> = found.iter().map(|near| self.score(query, index(near.1))).collect();
        scores.sort_unstable_by(|a, b| b.total_cmp(a));
        scores.iter().take(LIMIT).filter(|score| **score >= *tenth).count()
    }

    /// The mean recall of the queries run one after the other, and the time of a query.
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a ratio of small counts")]
    fn one_at_a_time(&self) -> (f64, Duration) {
        let (mut hits, mut searching) = (0, Duration::ZERO);
        for query in &self.queries {
            let start = Instant::now();
            let found = self.search(&query.0);
            searching += start.elapsed();
            hits += self.hits(query, &found);
        }
        (hits as f64 / (QUERIES * LIMIT) as f64, searching / QUERIES as u32)
    }

    /// The mean recall of the queries when `clients` run all of them at once, and how many
    /// queries end per second.
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a ratio of small counts")]
    fn at_once(&self, clients: usize) -> (f64, f64) {
        let start = Instant::now();
        let found: Vec<Vec<Vec<Near>>> = std::thread::scope(|scope| {
            let clients: Vec<_> =
                (0..clients).map(|_| scope.spawn(|| self.queries.iter().map(|query| self.search(&query.0)).collect())).collect();
            clients.into_iter().map(|client| client.join().unwrap()).collect()
        });
        let elapsed = start.elapsed();
        let hits: usize =
            found.iter().flat_map(|client| self.queries.iter().zip(client)).map(|(query, found)| self.hits(query, found)).sum();
        let queries = (clients * QUERIES) as f64;
        (hits as f64 / (queries * LIMIT as f64), queries / elapsed.as_secs_f64())
    }
}
