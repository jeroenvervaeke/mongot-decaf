//! The initial sync of the public benchmark's 100,000 normalised vectors of 768 dimensions, from
//! the raw batches that mongod sends to an index whose graph is built.
//! `cargo test --release -p mongot initial_sync_of_vectors -- --ignored --nocapture`

use std::time::{Duration, Instant};

use bson::{RawDocumentBuf, doc};
use rayon::prelude::*;

use super::*;
use crate::engine::load;
use crate::model::{CatalogEntry, Generation, IndexKey};
use crate::stored::{StoredDefinition, UnknownFields};

const DOCS: usize = 100_000;
const DIMENSIONS: usize = 768;
/// mongod's largest reply.
const BATCH_BYTES: usize = 16 << 20;

/// `mulberry32`, the generator of `gen.js`, so that the documents are the same.
pub(super) struct Random(pub(super) u32);

impl Random {
    pub(super) fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6d2b_79f5);
        let seed = self.0;
        let mut t = (seed ^ (seed >> 15)).wrapping_mul(1 | seed);
        t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }
}

pub(super) fn documents() -> Vec<RawDocumentBuf> {
    let mut random = Random(12345);
    (0..DOCS)
        .map(|id| {
            let vector: Vec<f64> = (0..DIMENSIONS).map(|_| random.next() * 2.0 - 1.0).collect();
            let norm = vector.iter().map(|value| value * value).sum::<f64>().sqrt();
            let normalised: Vec<f64> = vector.iter().map(|value| value / norm).collect();
            let category = (random.next() * 10.0).floor();
            RawDocumentBuf::try_from(&doc! {"_id": i32::try_from(id).unwrap(), "v": normalised, "cat": category}).unwrap()
        })
        .collect()
}

fn batches(documents: &[RawDocumentBuf]) -> Vec<&[RawDocumentBuf]> {
    let per_batch = BATCH_BYTES / documents[0].as_bytes().len();
    documents.chunks(per_batch).collect()
}

pub(super) fn live_index() -> Arc<LiveIndex> {
    let (index_id, collection_uuid) = (bson::oid::ObjectId::from_bytes([1; 12]), bson::Uuid::from_bytes([2; 16]));
    let fields = vec![
        doc! {"type": "vector", "path": "v", "numDimensions": 768, "similarity": "cosine"},
        doc! {"type": "filter", "path": "cat"},
        doc! {"type": "filter", "path": "_id"},
    ];
    let definition = doc! {
        "indexID": index_id, "name": "vec", "database": "fz", "lastObservedCollectionName": "vec", "collectionUUID": collection_uuid,
        "type": "vectorSearch", "fields": fields, "definitionVersion": 0_i64, "definitionVersionCreatedAt": "2024-01-02T03:04:05Z",
    };
    let stored = StoredDefinition::parse(&definition, UnknownFields::Reject).unwrap();
    let key = IndexKey { collection_uuid, index_name: "vec".into() };
    let entry = CatalogEntry { key, index_id, definition, customer_definition: None, schema_version: 1 };
    Arc::new(LiveIndex::new(entry, stored, 0, Generation::default()))
}

/// As `IndexTarget::apply` and `scan_finished` do it, without the store.
#[test]
#[ignore = "a measurement that takes minutes"]
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a rate")]
fn initial_sync_of_vectors() {
    let documents = documents();
    let live = live_index();
    let (mut decoding, mut indexing) = (Duration::ZERO, Duration::ZERO);
    let started = Instant::now();
    for batch in batches(&documents) {
        let decoded = Instant::now();
        let changes: Vec<Change> =
            load::indexing(|| batch.par_iter().map(|raw| Change::Upsert(Document::try_from(raw.as_ref()).unwrap())).collect());
        decoding += decoded.elapsed();
        let indexed = Instant::now();
        index(&live.engine, &changes, None).unwrap();
        indexing += indexed.elapsed();
        drop(live.engine.read().unwrap().snapshot());
        live.clone().compact();
    }
    let scanned = started.elapsed();
    live.finish_compaction();
    let total = started.elapsed();
    let rate = DOCS as f64 / total.as_secs_f64();
    println!(
        "scan {scanned:?} (decode {decoding:?}, index {indexing:?}), graph after the scan {:?}, total {total:?}: {rate:.0} docs/s",
        total - scanned
    );
    assert_eq!(live.num_docs(), DOCS as u64);
}
