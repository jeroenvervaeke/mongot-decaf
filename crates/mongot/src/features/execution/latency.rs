//! Throughput of the public benchmark's `compound` and `fuzzy` queries over its 1,000,000 text
//! documents, with 1, 8 and 32 clients, after a warm-up with 4 that also fills the filter cache.
//! `cargo test --release -p mongot compound_query_throughput -- --ignored --nocapture`
//! `facet_query_throughput` measures the benchmark's string facet over a text operator,
//! `phrase_query_throughput`, `term_query_throughput` and `highlight_query_throughput` those classes.

use std::sync::RwLock;
use std::time::{Duration, Instant};

use super::*;

/// The documents and the vocabulary of the benchmark's `gen.js`.
const DOCS: usize = 1_000_000;
const VOCAB: f64 = 5000.0;
const QUERIES: usize = 200;
const SECONDS: u64 = 8;

/// `mulberry32`, the generator of `gen.js`, so that the documents are the same.
struct Random(u32);

impl Random {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6d2b_79f5);
        let seed = self.0;
        let mut t = (seed ^ (seed >> 15)).wrapping_mul(1 | seed);
        t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }

    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::as_conversions, reason = "test data")]
    fn below(&mut self, n: f64) -> u32 {
        (self.next() * n).floor() as u32
    }

    fn word(&mut self) -> String {
        let n = self.below_skewed();
        let suffix = ["", "ing", "ed", "s"][usize::try_from(n % 4).unwrap()];
        format!("w{}{suffix}", base36(n))
    }

    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::as_conversions, reason = "test data")]
    fn below_skewed(&mut self) -> u32 {
        (self.next().powf(2.5) * VOCAB).floor() as u32
    }

    fn words(&mut self, n: usize) -> String {
        (0..n).map(|_| self.word()).collect::<Vec<_>>().join(" ")
    }
}

fn base36(mut n: u32) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit(n % 36, 36).unwrap());
        n /= 36;
        if n == 0 {
            return digits.iter().rev().collect();
        }
    }
}

fn text(random: &mut Random, id: usize) -> Document {
    let (title, body) = (random.words(3), random.words(12));
    let category = format!("c{:02}", 1 + random.below(50.0));
    let year = 1950 + random.below(75.0);
    let published = bson::DateTime::from_millis(1_000_000_000_000 + i64::from(random.below(7e11)));
    let rating = random.next() * 10.0;
    doc! {"_id": i64::try_from(id).unwrap(), "title": title, "body": body, "category": category, "year": year, "published": published, "rating": rating}
}

fn engine() -> Engine {
    let fields = doc! {"title": {"type": "string"}, "body": {"type": "string"}, "category": [{"type": "token"}, {"type": "stringFacet"}],
    "year": {"type": "number"}, "published": {"type": "date"}, "rating": {"type": "number"}};
    let engine = RwLock::new(Engine::new("default", &doc! {"mappings": {"dynamic": false, "fields": fields}}));
    let mut random = Random(12345);
    for start in (0..DOCS).step_by(10_000) {
        let documents: Vec<Document> = (start..start + 10_000).map(|id| text(&mut random, id)).collect();
        let mut own = engine.write().unwrap();
        let read = own.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| own.append(analyzed));
        drop(own);
        crate::engine::compact(&engine);
    }
    engine.into_inner().unwrap()
}

fn queries(query: impl Fn(&mut Random) -> Document) -> Vec<Document> {
    let mut random = Random(1);
    (0..QUERIES).map(|_| query(&mut random)).collect()
}

fn term(random: &mut Random) -> Document {
    doc! {"text": {"query": random.word(), "path": "body"}}
}

fn phrase(random: &mut Random) -> Document {
    doc! {"phrase": {"query": random.words(2), "path": "body", "slop": 1}}
}

fn highlight(random: &mut Random) -> Document {
    doc! {"text": {"query": random.word(), "path": "body"}, "highlight": {"path": "body"}}
}

fn compound(word: String) -> Document {
    doc! {"compound": {"must": [{"text": {"query": word, "path": "body"}}], "filter": [{"range": {"path": "year", "gte": 1980}}],
    "should": [{"equals": {"path": "category", "value": "c01"}}]}}
}

fn fuzzy(word: String) -> Document {
    doc! {"text": {"query": word, "path": "body", "fuzzy": {"maxEdits": 1}}}
}

fn facet(word: String) -> Document {
    doc! {"facet": {"operator": {"text": {"query": word, "path": "body"}}, "facets": {"c": {"type": "string", "path": "category"}}}}
}

/// `SEARCH_META` and the ids and scores of the first batch, as the cursor gives them.
fn first_batch(engine: &Engine, query: &Document) -> Vec<RawDocumentBuf> {
    let _running = crate::metrics::server::SERVER.running.hold();
    let options = RowOptions { sequence_tokens: false, intermediate: false, omit_rows: false, explained: false };
    let mut execution = Execution::new(SearchQuery::parse(query.clone()).unwrap(), engine, options, 1024).unwrap();
    let summary = execution.start(10, None).unwrap();
    let mut rows = vec![crate::bsonx::encode(&summary.meta).unwrap()];
    rows.extend(execution.rows(10).unwrap());
    rows
}

/// Queries per second and the median and 99th percentile latency of `clients` threads that each
/// send the queries one after another.
fn measure(engine: &Engine, queries: &[Document], clients: usize) -> (f64, Duration, Duration) {
    let deadline = Instant::now() + Duration::from_secs(SECONDS);
    let mut times: Vec<Duration> = std::thread::scope(|scope| {
        let client = |first: usize| {
            move || {
                let mut times = Vec::new();
                for query in queries.iter().cycle().skip(first * 7).take_while(|_| Instant::now() < deadline) {
                    let started = Instant::now();
                    std::hint::black_box(first_batch(engine, query));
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
fn compound_query_throughput() {
    throughput(&queries(|random| compound(random.word())));
}

/// `cargo test --release -p mongot fuzzy_query_throughput -- --ignored --nocapture`
#[test]
#[ignore = "a measurement that takes minutes"]
fn fuzzy_query_throughput() {
    throughput(&queries(|random| fuzzy(random.word())));
}

/// `cargo test --release -p mongot facet_query_throughput -- --ignored --nocapture`
#[test]
#[ignore = "a measurement that takes minutes"]
fn facet_query_throughput() {
    throughput(&queries(|random| facet(random.word())));
}

/// `cargo test --release -p mongot phrase_query_throughput -- --ignored --nocapture`
#[test]
#[ignore = "a measurement that takes minutes"]
fn phrase_query_throughput() {
    throughput(&queries(phrase));
}

/// `cargo test --release -p mongot term_query_throughput -- --ignored --nocapture`
#[test]
#[ignore = "a measurement that takes minutes"]
fn term_query_throughput() {
    throughput(&queries(term));
}

/// `cargo test --release -p mongot highlight_query_throughput -- --ignored --nocapture`
#[test]
#[ignore = "a measurement that takes minutes"]
fn highlight_query_throughput() {
    throughput(&queries(highlight));
}

fn throughput(queries: &[Document]) {
    let started = Instant::now();
    let engine = engine();
    let segments = engine.segments();
    println!("indexed in {:?}, (segments, documents) {segments:?}", started.elapsed());
    // A digest of every first batch, to see that a change keeps the results.
    let digest = queries.iter().flat_map(|query| first_batch(&engine, query)).fold(0_u64, |digest, row| {
        row.as_bytes().iter().fold(digest, |digest, byte| digest.wrapping_mul(31).wrapping_add(u64::from(*byte)))
    });
    println!("digest of the first batches {digest:016x}");
    measure(&engine, queries, 4);
    // `CLIENTS=32` measures only that, to profile it.
    let only = std::env::var("CLIENTS").ok().and_then(|clients| clients.parse().ok());
    for clients in only.map_or(vec![1, 8, 32], |clients| vec![clients]) {
        let (rate, median, p99) = measure(&engine, queries, clients);
        println!("{clients} clients: {rate:.0} queries/s, p50 {median:?}, p99 {p99:?}");
    }
}
