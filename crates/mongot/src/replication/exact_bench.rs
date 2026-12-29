//! Throughput of exact and approximate `$vectorSearch` over the public benchmark's 100,000
//! normalised vectors of 768 dimensions, read from their files through a warm cache as a server
//! does after a commit, with 1, 8 and 32 clients at once. Digests of the results of 200 queries
//! show that a change keeps them; the graph is built on one thread so that two runs have the same.
//! `TMPDIR=<a disk> cargo test --release -p mongot vector_search_throughput -- --ignored --nocapture`

use std::time::{Duration, Instant};

use super::sync_bench::{Random, documents, live_index};
use super::*;
use crate::engine::vector::{Search, Vector};

const QUERIES: usize = 200;
const SECONDS: u64 = 6;

/// Normalised random query vectors, as the benchmark draws them.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "test vectors")]
fn queries() -> Vec<Vector> {
    let mut random = Random(777);
    let vector = |random: &mut Random| {
        let values: Vec<f64> = (0..768).map(|_| random.next() * 2.0 - 1.0).collect();
        let norm = values.iter().map(|value| value * value).sum::<f64>().sqrt();
        Vector::Float(values.iter().map(|value| (value / norm) as f32).collect())
    };
    (0..QUERIES).map(|_| vector(&mut random)).collect()
}

fn search(vector: &Vector, candidates: Option<usize>) -> Search<'_> {
    Search { field: 0, vector, candidates, limit: 10, filter: None, average: false }
}

/// The `_id` and the score bits of every hit of every query, folded.
fn digest(engine: &Engine, queries: &[Vector], candidates: Option<usize>) -> u64 {
    let hits = queries.iter().flat_map(|query| engine.nearest(&search(query, candidates)).into_iter().take(10));
    let text = hits.map(|(score, doc)| format!("{:?}{:08x}", engine.id_of(doc), score.to_bits())).collect::<String>();
    text.bytes().fold(0_u64, |digest, byte| digest.wrapping_mul(31).wrapping_add(u64::from(byte)))
}

/// Queries per second and the median and 99th percentile latency of `clients` threads that each
/// send the queries one after another.
fn measure(engine: &Engine, queries: &[Vector], candidates: Option<usize>, clients: usize) -> (f64, Duration, Duration) {
    let deadline = Instant::now() + Duration::from_secs(SECONDS);
    let mut times: Vec<Duration> = std::thread::scope(|scope| {
        let client = |first: usize| {
            move || {
                let mut times = Vec::new();
                for query in queries.iter().cycle().skip(first * 7).take_while(|_| Instant::now() < deadline) {
                    let started = Instant::now();
                    std::hint::black_box(engine.nearest(&search(query, candidates)));
                    times.push(started.elapsed());
                }
                times
            }
        };
        let spawn = |first| std::thread::Builder::new().stack_size(crate::STACK_BYTES).spawn_scoped(scope, client(first)).unwrap();
        let threads: Vec<_> = (0..clients).map(spawn).collect();
        threads.into_iter().flat_map(|thread| thread.join().unwrap()).collect()
    });
    times.sort();
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a rate")]
    let rate = times.len() as f64 / SECONDS as f64;
    (rate, times[times.len() / 2], times[times.len() * 99 / 100])
}

#[test]
#[ignore = "a measurement that takes minutes"]
fn vector_search_throughput() {
    let documents = documents();
    let live = live_index();
    for batch in documents.chunks(5_000) {
        let changes: Vec<Change> = batch.iter().map(|raw| Change::Upsert(Document::try_from(raw.as_ref()).unwrap())).collect();
        index(&live.engine, &changes, None).unwrap();
    }
    // On one thread and after the last batch, the graph is the same in every run, so that the
    // digests of two builds can be compared.
    engine::load::set_closed(true);
    live.finish_compaction();
    engine::load::set_closed(false);
    let folder = crate::scratch::Scratch::new("exact-bench");
    let mut files = engine::Files::new(folder.to_path_buf());
    let mut engine = live.engine.write().unwrap();
    files.save(&engine).unwrap();
    engine.vectors.offload(&files.disk());
    engine::pages::set_capacity(2 << 30);
    let engine = &*engine;
    let queries = queries();
    println!("exact digest {:016x}", digest(engine, &queries, None));
    for (label, candidates) in [("ann", Some(100)), ("ann-1000", Some(1000))] {
        // Walks on several threads find a little more or less from run to run.
        println!("{label} digest on several threads {:016x}", digest(engine, &queries, candidates));
        let _queries: Vec<_> = (0..rayon::current_num_threads()).map(|_| engine::load::Running::start()).collect();
        println!("{label} digest on one thread {:016x}", digest(engine, &queries, candidates));
    }
    let only = std::env::var("CLIENTS").ok().and_then(|clients| clients.parse().ok());
    let labels = std::env::var("LABELS").unwrap_or_else(|_| "exact ann".to_owned());
    for (label, candidates) in [("exact", None), ("ann", Some(100)), ("ann-1000", Some(1000))] {
        if !labels.split(' ').any(|wanted| wanted == label) {
            continue;
        }
        measure(engine, &queries, candidates, 4);
        for clients in only.map_or(vec![1, 8, 32], |clients| vec![clients]) {
            let (rate, median, p99) = measure(engine, &queries, candidates, clients);
            println!("{label} {clients} clients: {rate:.0} queries/s, p50 {median:?}, p99 {p99:?}");
        }
    }
}
