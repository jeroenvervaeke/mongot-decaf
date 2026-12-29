//! The vectors of an index: per field the rows with the vectors of its documents, a graph over
//! them, and the scores Lucene gives.
//!
//! A clone is cheap and does not see documents that are added later. The engine clones the
//! vectors with its segments, so a search holds no lock, and the graph grows while searches walk
//! it. Documents are known by the serial number of their version, which merges do not change.

mod blocks;
mod coarse;
mod column;
mod element;
mod graph;
pub mod kernels;
mod quantize;
mod rows;
mod saved;
mod schema;
mod similarity;
mod stored;
mod together;
mod value;

use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use bson::Document;

use super::load::{Running, indexing_threads};
use super::segment::Part;
use super::window::{at, bit_set, contains, insert, narrow, slots};
use super::{DocId, Engine, Query};
use blocks::{BLOCK, Blocks};
use column::{Added, Change, Column};
pub use rows::Serial;
pub use saved::{Chunk, ChunkReader, ChunkWriter, Disk, Place};
pub use schema::{Field, Schema};
pub use stored::{ChunkFile, Damaged};
pub use value::Vector;

/// A score with the document it belongs to.
pub type Hit = (f32, DocId);

/// How many times documents were added together is kept for an explain.
const FLUSHES: usize = 100;

/// How many filters keep their rows.
const FILTERS: usize = 32;

/// One query: the nearest vectors of a field among the accepted documents.
pub struct Search<'a> {
    pub field: usize,
    pub vector: &'a Vector,
    /// How many vectors an approximate search keeps; `None` searches exactly.
    pub candidates: Option<usize>,
    pub limit: usize,
    /// The documents the search may find; all without a filter.
    pub filter: Option<&'a Query>,
    /// A document with several vectors scores as their average instead of their best.
    pub average: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct VectorIndex {
    /// A saved index takes its schema from the definition.
    #[serde(skip)]
    pub schema: Arc<Schema>,
    columns: Vec<Column>,
    /// For each group of documents that were added together, the first serial number and the first
    /// of the segments that Lucene would flush them to, one per indexing thread.
    flushes: Arc<Vec<(Serial, usize)>>,
    segments: usize,
    /// Counts the changes of the rows.
    version: u64,
    #[serde(skip)]
    filters: Arc<Mutex<Vec<Filtered>>>,
    #[serde(skip)]
    passes: Arc<together::Passes>,
}

/// The rows of a field that a filter accepts, kept for the next query with the same filter, as
/// Lucene's query cache keeps the documents of one.
#[derive(Debug)]
struct Filtered {
    version: u64,
    field: usize,
    kind: std::mem::Discriminant<Vector>,
    filter: Query,
    rows: Arc<Vec<u64>>,
}

/// Work that was done on a clone of a column of the index.
pub struct Upkeep {
    column: usize,
    change: Change,
}

impl VectorIndex {
    pub fn new(schema: Arc<Schema>) -> Self {
        Self { columns: schema.fields.iter().map(Column::new).collect(), schema, ..Self::default() }
    }

    /// Adds the vectors of documents that were read together to an index without documents.
    pub fn add(&mut self, documents: Vec<(Serial, Vec<Vec<Vector>>)>) {
        let Some((first, _)) = documents.first() else {
            return;
        };
        Arc::make_mut(&mut self.flushes).push((*first, self.segments));
        let (writers, start) = (indexing_threads(), self.segments);
        self.segments += documents.len().min(writers);
        let mut added: Vec<Vec<Added>> = self.columns.iter().map(|_| Vec::new()).collect();
        for (position, (serial, fields)) in documents.into_iter().enumerate() {
            let segment = start + position % writers;
            for (added, vectors) in added.iter_mut().zip(fields) {
                added.extend(vectors.into_iter().map(|vector| Added { serial, segment, vector }));
            }
        }
        for ((column, field), added) in self.columns.iter_mut().zip(&self.schema.fields).zip(added) {
            column.add(field, added.into_iter());
        }
    }

    /// Adds the documents of another index, which are numbered from `first` on here.
    pub fn append(&mut self, other: &Self, first: Serial) {
        self.version += 1;
        let flushes = Arc::make_mut(&mut self.flushes);
        flushes.extend(other.flushes.iter().map(|(serial, segment)| (first + serial, self.segments + segment)));
        if flushes.len() > FLUSHES {
            flushes.remove(1);
        }
        self.segments += other.segments;
        self.columns.iter_mut().zip(&other.columns).for_each(|(column, other)| column.append(other, first));
    }

    /// Takes a document out of every later search.
    pub fn delete(&mut self, serial: Serial) {
        self.version += 1;
        self.columns.iter_mut().for_each(|column| column.delete(serial));
    }

    /// Counts the changes, those of the graphs included.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// How many segments Lucene would have flushed.
    pub fn segments(&self) -> usize {
        self.segments
    }

    /// The segment Lucene would have flushed a document to.
    pub fn segment_of(&self, serial: Serial) -> usize {
        let flush = self.flushes.get(self.flushes.partition_point(|(first, _)| *first <= serial).saturating_sub(1));
        let (first, segment) = flush.copied().unwrap_or_default();
        segment + usize::try_from(serial - first).unwrap_or_default() % indexing_threads()
    }

    /// Whether the document has a vector of the query's element type in the field.
    pub fn has_vector(&self, search: &Search<'_>, serial: Serial) -> bool {
        self.columns.get(search.field).is_some_and(|column| column.has(search.vector, serial))
    }

    /// Whether `upkeep` has work to do.
    pub fn needs_upkeep(&self) -> bool {
        self.columns.iter().zip(&self.schema.fields).any(|(column, field)| column.needs_upkeep(field))
    }

    /// Work that keeps searches fast, if there is any. It takes long and needs only a clone.
    pub fn upkeep(&self) -> Option<Upkeep> {
        let mut columns = self.columns.iter().zip(&self.schema.fields).enumerate();
        columns.find_map(|(position, (column, field))| Some(Upkeep { column: position, change: column.upkeep(field)? }))
    }

    /// Lets finished work take over what happened to the index since it began.
    pub fn follow(&self, upkeep: &mut Upkeep) {
        self.columns.get(upkeep.column).into_iter().for_each(|column| column.follow(&mut upkeep.change));
    }

    /// Puts finished work in place. Gives back what it replaces, because freeing that takes time.
    pub fn install(&mut self, upkeep: Upkeep) -> Option<Box<dyn Send>> {
        self.version += 1;
        self.columns.get_mut(upkeep.column).map(|column| column.install(upkeep.change))
    }
}

impl Engine {
    /// The documents nearest to the query, best first, before the cut to `limit`: those of the
    /// `candidates` best vectors for an approximate search.
    pub fn nearest(&self, search: &Search<'_>) -> Vec<Hit> {
        let _running = Running::start();
        let vectors = &self.vectors;
        let (Some(field), Some(column)) = (vectors.schema.fields.get(search.field), vectors.columns.get(search.field)) else {
            return Vec::new();
        };
        let matching = search.filter.map(|filter| self.filtered(search, filter, column.serials(search.vector), field.nested));
        let passes = (&*vectors.passes, (vectors.version, search.field));
        let found = column.search(field, search, matching.as_deref().map(Vec::as_slice), passes).into_iter();
        found.filter_map(|(score, serial)| Some((score, self.doc_with(serial)?))).collect()
    }

    /// How many documents an exact search looks at: those with a vector of the type of the query
    /// that the filter accepts.
    pub fn searched(&self, search: &Search<'_>) -> usize {
        let vectors = &self.vectors;
        let (Some(field), Some(column)) = (vectors.schema.fields.get(search.field), vectors.columns.get(search.field)) else {
            return 0;
        };
        let matching = search.filter.map(|filter| self.filtered(search, filter, column.serials(search.vector), field.nested));
        column.searched(search.vector, matching.as_deref().map(Vec::as_slice))
    }

    /// The rows whose documents a filter accepts.
    fn filtered(&self, search: &Search<'_>, filter: &Query, serials: &Blocks<Serial>, nested: bool) -> Arc<Vec<u64>> {
        let (version, kind) = (self.vectors.version, std::mem::discriminant(search.vector));
        let filters = || self.vectors.filters.lock().unwrap_or_else(PoisonError::into_inner);
        let is_same =
            |known: &&Filtered| (known.version, known.field, known.kind) == (version, search.field, kind) && known.filter == *filter;
        let known = filters().iter().find(is_same).map(|known| known.rows.clone());
        known.unwrap_or_else(|| {
            let rows = Arc::new(self.rows_of(serials, &filter.clone().masks(self), nested));
            // A filter that a stop cut short misses rows, so it is not kept for the next query.
            if crate::stop::requested() {
                return rows;
            }
            let mut filters = filters();
            filters.retain(|known| known.version == version);
            if filters.len() == FILTERS {
                filters.remove(0);
            }
            filters.push(Filtered { version, field: search.field, kind, filter: filter.clone(), rows: rows.clone() });
            rows
        })
    }

    /// The rows whose documents are in `masks`, which has a bit set of documents per segment. A
    /// document of a nested field can have several rows.
    fn rows_of(&self, serials: &Blocks<Serial>, masks: &[Vec<u64>], nested: bool) -> Vec<u64> {
        let mut rows = bit_set(serials.len());
        let parts: Vec<_> = self.parts.iter().zip(masks).map(|(part, mask)| part.segment.in_serial_order(mask)).collect();
        let mut parts = parts.iter().filter(|(serials, _)| !serials.is_empty()).peekable();
        for (block, serials) in serials.blocks().enumerate() {
            let start = block * BLOCK;
            let (Some(first), Some(last)) = (serials.first(), serials.last()) else {
                continue;
            };
            while parts.next_if(|(documents, _)| documents.last() < Some(first)).is_some() {}
            let Some((documents, mask)) = parts.peek() else {
                break;
            };
            let place = |serial: &Serial| documents.binary_search(serial).ok();
            // Mostly neighbouring rows belong to neighbouring documents.
            if let (Some(from), Some(to)) = (place(first), place(last))
                && !nested
                && to - from + 1 == serials.len()
            {
                copy_bits(mask, from, serials.len(), &mut rows, start);
                continue;
            }
            // Both the rows and the documents are in the order of their serial numbers.
            for (documents, mask) in parts.clone().take_while(|(documents, _)| documents.first() <= Some(last)) {
                let mut doc = documents.partition_point(|serial| serial < first);
                for (row, serial) in (start..).zip(serials) {
                    while documents.get(doc).is_some_and(|own| own < serial) {
                        doc += 1;
                    }
                    if documents.get(doc) == Some(serial) && contains(mask, doc) {
                        insert(&mut rows, row);
                    }
                }
            }
        }
        rows
    }

    /// The live document with a serial number.
    fn doc_with(&self, serial: Serial) -> Option<DocId> {
        let part = self.parts.get(self.parts.partition_point(|part| part.segment.last_serial() < Some(serial)))?;
        let doc = part.segment.with_serial(serial)?;
        part.is_live(doc).then_some(part.base + doc)
    }

    /// The serial number of a document.
    pub fn serial_of(&self, doc: DocId) -> Option<Serial> {
        let (part, own) = self.part(doc)?;
        part.segment.serials.get(at(own)).copied()
    }

    /// The part of a document that `returnStoredSource` returns.
    pub fn stored(&self, doc: DocId) -> Option<Document> {
        let (part, own) = self.part(doc)?;
        part.segment.sources.document(own)
    }

    /// The serial of the root of every live document, embedded ones included.
    pub fn live_roots(&self) -> impl Iterator<Item = Serial> {
        self.parts.iter().flat_map(|part| {
            let root = |doc: DocId| part.segment.ancestors(doc).last().unwrap_or(doc);
            let live = (0..narrow(part.segment.len())).filter(|doc| part.is_live(*doc));
            live.filter_map(move |doc| part.segment.serials.get(at(root(doc))).copied())
        })
    }

    /// The live documents that have an `_id`.
    pub fn live_docs(&self) -> impl Iterator<Item = DocId> {
        let live = |part: &Part| slots(&part.segment.roots).map(narrow).filter(|doc| part.is_live(*doc)).collect::<Vec<_>>();
        self.parts.iter().flat_map(move |part| live(part).into_iter().map(|doc| part.base + doc))
    }
}

/// Copies `len` bits from place `from` of one bit set to place `to` of another, which has none
/// there. `to` is the start of a word.
fn copy_bits(source: &[u64], from: usize, len: usize, target: &mut [u64], to: usize) {
    let (word, shift) = (from / 64, from % 64);
    let at = |word: usize| source.get(word).copied().unwrap_or_default();
    for (offset, target) in target.iter_mut().skip(to / 64).take(len.div_ceil(64)).enumerate() {
        let low = at(word + offset) >> shift;
        let high = if shift == 0 { 0 } else { at(word + offset + 1) << (64 - shift) };
        let rest = len - offset * 64;
        *target = (low | high) & if rest < 64 { (1 << rest) - 1 } else { u64::MAX };
    }
}

#[cfg(test)]
mod tests {
    use bson::spec::BinarySubtype;
    use bson::{Binary, Bson, Document, bson, doc};
    use rstest::rstest;

    use super::*;
    use crate::definition::{IndexKind, parse_stored};

    fn index(definition: Document, documents: &[Document]) -> Engine {
        let schema = Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
        let mut engine = Engine::new("i", &definition).with_vectors(schema);
        add(&mut engine, documents);
        engine
    }

    fn add(engine: &mut Engine, documents: &[Document]) {
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
    }

    fn field(similarity: &str, dimensions: i32, quantization: &str) -> Document {
        doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": dimensions, "similarity": similarity, "quantization": quantization}]}
    }

    /// The `_id` and score of every hit.
    fn search(engine: &Engine, vector: Vector, candidates: Option<usize>, average: bool) -> Vec<(i32, f64)> {
        let search = Search { field: 0, vector: &vector, candidates, limit: 10, filter: None, average };
        ids(engine, &engine.nearest(&search))
    }

    fn ids(engine: &Engine, hits: &[Hit]) -> Vec<(i32, f64)> {
        hits.iter().map(|(score, doc)| (engine.id_of(*doc).unwrap().as_i32().unwrap(), f64::from(*score))).collect()
    }

    fn packed(kind: u8, bytes: &[u8]) -> Bson {
        Bson::Binary(Binary { subtype: BinarySubtype::Vector, bytes: [&[kind, 0], bytes].concat() })
    }

    #[rstest]
    #[case("euclidean", [1.0, 0.0], &[(1, 1.0), (2, 0.333_333_343_267_440_8), (3, 0.200_000_002_980_232_24), (4, 0.166_666_671_633_720_4)])]
    #[case("dotProduct", [0.0, 1.0], &[(4, 1.5), (2, 1.0), (1, 0.5), (3, 0.5)])]
    #[case("cosine", [0.0, 1.0], &[(2, 1.0), (4, 1.0), (1, 0.5), (3, 0.5)])]
    fn floats_score_as_lucene_scores_them(#[case] similarity: &str, #[case] query: [f32; 2], #[case] expected: &[(i32, f64)]) {
        let documents = [
            doc! {"_id": 1, "v": [1.0, 0.0]},
            doc! {"_id": 2, "v": [0, 1_i64]},
            doc! {"_id": 3, "v": [-1.0, 0.0]},
            doc! {"_id": 4, "v": [0.0, 2.0]},
        ];
        let index = index(field(similarity, 2, "none"), &documents);
        assert_eq!(search(&index, Vector::Float(query.to_vec()), None, false), expected);
    }

    #[test]
    fn int8_and_bit_vectors_score_in_their_own_columns() {
        let documents =
            [doc! {"_id": 1, "v": packed(0x03, &[1, 0])}, doc! {"_id": 2, "v": packed(0x03, &[2, 0])}, doc! {"_id": 3, "v": [1.0, 0.0]}];
        let dot = index(field("dotProduct", 2, "none"), &documents);
        assert_eq!(search(&dot, Vector::Int8(vec![1, 0]), None, false), [(2, 0.500_030_517_578_125), (1, 0.500_015_258_789_062_5)]);
        let documents = [doc! {"_id": 1, "v": packed(0x10, &[0x80])}, doc! {"_id": 2, "v": packed(0x10, &[0xff])}];
        let bits = index(field("euclidean", 8, "none"), &documents);
        assert_eq!(search(&bits, Vector::Bit(vec![0x80]), Some(10), false), [(1, 1.0), (2, 0.125)]);
    }

    #[test]
    fn vectors_a_field_cannot_hold_are_skipped() {
        let documents = [
            doc! {"_id": 1, "v": [1.0, 0.0]},
            doc! {"_id": 2, "v": [1.0, 0.0, 0.0]},
            doc! {"_id": 3, "v": "text"},
            doc! {"_id": 4, "v": [1.0, "x"]},
            doc! {"_id": 5, "v": [0.0, 0.0]},
            doc! {"_id": 6, "v": packed(0x10, &[0x80])},
        ];
        let index = index(field("cosine", 2, "none"), &documents);
        assert_eq!(search(&index, Vector::Float(vec![1.0, 0.0]), None, false), [(1, 1.0)]);
    }

    #[test]
    fn a_replaced_or_deleted_document_is_found_by_its_last_vector_only() {
        let mut index = index(field("euclidean", 2, "none"), &[doc! {"_id": 1, "v": [1.0, 0.0]}, doc! {"_id": 2, "v": [0.0, 1.0]}]);
        add(&mut index, &[doc! {"_id": 1, "v": [0.0, 2.0]}]);
        index.delete(&Bson::Int32(2));
        assert_eq!(search(&index, Vector::Float(vec![0.0, 1.0]), None, false), [(1, 0.5)]);
    }

    #[test]
    fn a_scalar_quantized_field_scores_by_the_codes_of_each_segment_unless_the_search_is_exact() {
        let vector = |first: f64, second: f64| bson!([first, second, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let documents =
            [doc! {"_id": 1, "v": vector(1.0, 0.0)}, doc! {"_id": 2, "v": vector(0.0, 1.0)}, doc! {"_id": 3, "v": vector(0.9, 0.1)}];
        let index = index(field("euclidean", 8, "scalar"), &documents);
        let query = || Vector::read(&vector(1.0, 0.0)).unwrap().unwrap();
        let expected = if std::thread::available_parallelism().map_or(1, usize::from) >= 3 {
            0.990_252_852_439_880_4
        } else {
            0.979_470_193_386_077_9
        };
        assert_eq!(search(&index, query(), Some(10), false), [(1, 1.0), (3, expected), (2, 0.333_333_343_267_440_8)]);
        assert_eq!(search(&index, query(), None, false)[1], (3, 0.980_392_158_031_463_6));
    }

    #[test]
    fn a_binary_quantized_field_finds_by_sign_and_scores_by_the_raw_vectors() {
        let documents = [
            doc! {"_id": 1, "v": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]},
            doc! {"_id": 2, "v": [-1.0, -1.0, -1.0, -1.0, -1.0, -1.0, -1.0, -1.0]},
        ];
        let index = index(field("euclidean", 8, "binary"), &documents);
        let hits = search(&index, Vector::Float(vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]), Some(100), false);
        assert_eq!(hits, [(1, 1.0), (2, 0.083_333_335_816_860_2)]);
    }

    #[rstest]
    #[case(false, 1.0)]
    #[case(true, 0.666_666_686_534_881_6)]
    fn a_nested_document_scores_as_its_best_or_its_average_vector(#[case] average: bool, #[case] score: f64) {
        let fields = bson!([{"type": "vector", "path": "sections.v", "numDimensions": 2, "similarity": "euclidean"}]);
        let documents =
            [doc! {"_id": 1, "sections": [{"v": [1.0, 0.0]}, {"v": [0.0, 1.0]}]}, doc! {"_id": 2, "sections": [{"v": [-1.0, 0.0]}]}];
        let index = index(doc! {"fields": fields, "nestedRoot": "sections"}, &documents);
        let hits = search(&index, Vector::Float(vec![1.0, 0.0]), Some(10), average);
        assert_eq!(hits, [(1, score), (2, 0.200_000_002_980_232_24)]);
    }

    #[test]
    fn documents_are_flushed_to_one_segment_per_writer() {
        let documents: Vec<Document> = (0..3).map(|id| doc! {"_id": id}).collect();
        let mut index = index(field("euclidean", 2, "none"), &documents);
        add(&mut index, &[doc! {"_id": 3}]);
        let first = indexing_threads().min(3);
        assert_eq!(index.vectors.segments(), first + 1);
        assert_eq!([0, 1, 2, 3].map(|serial| index.vectors.segment_of(serial)), [0, 1 % indexing_threads(), 2 % indexing_threads(), first]);
    }

    /// Vectors around 50 centers, the same on every run.
    fn clustered(count: i32, seed: i32) -> Vec<Vec<f32>> {
        let mut state = 7_u32.wrapping_add(seed.cast_unsigned());
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f32::from(u16::try_from(state >> 16).unwrap()) / 65_536.0 - 0.5
        };
        let centers: Vec<Vec<f32>> =
            (0..50).map(|center: u16| (0..16).map(|at: u16| f32::from(center * 31 % 17 * (at + 3) % 11) / 5.0).collect()).collect();
        (0..count).map(|row| centers[row as usize * 7 % 50].iter().map(|value| value + next()).collect()).collect()
    }

    fn documents(kind: &str, first: i32, count: i32, seed: i32) -> Vec<Document> {
        let vector = |values: &Vec<f32>| match kind {
            "floats" => Bson::from(values.iter().map(|value| f64::from(*value)).collect::<Vec<f64>>()),
            "bytes" => packed(0x03, &values.iter().map(|value| (value * 40.0) as i8 as u8).collect::<Vec<u8>>()),
            _ => packed(0x10, &values.iter().map(|value| (value * 100.0) as i32 as u8).collect::<Vec<u8>>()),
        };
        (first..).zip(clustered(count, seed)).map(|(id, values)| doc! {"_id": id, "v": vector(&values), "group": id % 10}).collect()
    }

    /// Exact searches that run at the same time share passes over the rows, and find what each
    /// finds alone, scores and order of equal scores included.
    #[rstest]
    fn exact_searches_at_the_same_time_find_what_each_finds_alone(#[values("euclidean", "cosine", "dotProduct")] similarity: &str) {
        let mut engine = index(field(similarity, 16, "none"), &documents("floats", 0, 6000, 1));
        // Equal vectors score the same, so the order of their documents decides.
        add(&mut engine, &documents("floats", 6000, 300, 1));
        let queries: Vec<Vector> = clustered(24, 9).into_iter().map(Vector::Float).collect();
        let alone: Vec<_> = queries.iter().map(|query| search(&engine, query.clone(), None, false)).collect();
        let barrier = std::sync::Barrier::new(queries.len());
        let together: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = queries
                .iter()
                .map(|query| {
                    scope.spawn(|| (0..3).map(|_| (barrier.wait(), search(&engine, query.clone(), None, false)).1).collect::<Vec<_>>())
                })
                .collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        for (alone, together) in alone.iter().zip(&together) {
            assert_eq!(alone.len(), 10);
            assert!(together.iter().all(|found| found == alone));
        }
    }

    /// The share of the ten nearest documents that approximate searches find.
    fn recall(engine: &Engine, queries: &[Document], filter: Option<&Query>) -> f64 {
        let mut found = 0;
        for query in queries {
            let vector = Vector::read(query.get("v").unwrap()).unwrap().unwrap();
            let search = |candidates| Search { field: 0, vector: &vector, candidates, limit: 10, filter, average: false };
            let exact = engine.nearest(&search(None));
            assert_eq!(exact.len(), 10);
            let near = engine.nearest(&search(Some(60)));
            // The two kinds of search round differently.
            found += near.iter().take(10).filter(|hit| hit.0 >= exact[9].0 * (1.0 - 1e-6)).count();
        }
        found as f64 / (10 * queries.len()) as f64
    }

    #[rstest]
    #[case("floats", "euclidean", 16)]
    #[case("floats", "cosine", 16)]
    #[case("floats", "dotProduct", 16)]
    #[case("bytes", "cosine", 16)]
    #[case("bits", "euclidean", 128)]
    fn a_graph_finds_the_nearest_vectors_through_filters_changes_and_deletes(
        #[case] kind: &str,
        #[case] similarity: &str,
        #[case] dimensions: i32,
    ) {
        let mut definition = field(similarity, dimensions, "none");
        definition.get_array_mut("fields").unwrap().push(doc! {"type": "filter", "path": "group"}.into());
        let engine = index(definition, &documents(kind, 0, 6_000, 1));
        let engine = std::sync::RwLock::new(engine);
        let queries = documents(kind, 0, 30, 99);
        let bound = |least: i64| std::ops::Bound::Included(crate::engine::Value::Long(least));
        let filters = [None, Some((0, 4)), Some((3, 3))].map(|range| {
            range.map(|(low, high)| Query::Typed("group".to_owned(), crate::engine::Predicate::Range(bound(low), bound(high))))
        });
        let check = |linked: bool| {
            let engine = engine.read().unwrap();
            for filter in &filters {
                let recall = recall(&engine, &queries, filter.as_ref());
                assert!(recall >= if linked { 0.93 } else { 1.0 }, "{recall} with {filter:?}");
            }
        };
        check(false);
        crate::engine::compact(&engine);
        check(true);
        assert!(engine.read().unwrap().vectors.columns[0].is_connected());
        // Two thirds get other vectors and some go; what waits for the graph is found too.
        add(&mut engine.write().unwrap(), &documents(kind, 0, 4_000, 2));
        check(true);
        (5_000..5_500).for_each(|id| engine.write().unwrap().delete(&Bson::Int32(id)));
        crate::engine::compact(&engine);
        check(true);
        let engine = engine.into_inner().unwrap();
        assert!(engine.vectors.columns[0].is_connected());
        assert_eq!(engine.vectors.columns[0].rows(), 5_500, "the rows of deleted documents are gone");
    }

    /// Groups of near vectors come one by one, so that a group can lose its links from the others.
    #[rstest]
    fn every_vector_can_be_reached_after_changes_in_any_order(#[values(1, 2, 3)] seed: u32) {
        let mut state = seed;
        let mut random = |end: i32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            i32::try_from(state >> 16).unwrap() % end
        };
        let engine = std::sync::RwLock::new(index(field("cosine", 16, "none"), &[]));
        let mut groups = Vec::new();
        for step in 0..30 {
            let deletes = random(1_000);
            (0..deletes).for_each(|_| engine.write().unwrap().delete(&Bson::Int32(random(20_000))));
            if step < 10 || random(3) > 0 {
                let group = (0..16).map(|_| f64::from(random(2_000)) / 100.0 - 10.0).collect::<Vec<_>>();
                let near =
                    |random: &mut dyn FnMut(i32) -> i32| group.iter().map(|value| value + f64::from(random(100)) / 1_000.0).collect();
                let mut document = |_| {
                    let vector: Vec<f64> = near(&mut random);
                    doc! {"_id": random(20_000), "v": vector}
                };
                let documents: Vec<_> = (0..2_000).map(&mut document).collect();
                add(&mut engine.write().unwrap(), &documents);
                groups.push(doc! {"v": near(&mut random)});
            }
            crate::engine::compact(&engine);
            let engine = engine.read().unwrap();
            assert!(engine.vectors.columns[0].is_connected(), "step {step}");
            // Scoring all vectors for each group takes most of the time.
            let checked = groups.iter().filter(|_| step % 6 == 5);
            let found = checked.map(|group| recall(&engine, std::slice::from_ref(group), None));
            found.enumerate().for_each(|(group, recall)| assert!(recall >= 0.8, "step {step}, group {group}: {recall}"));
        }
    }

    #[test]
    fn searches_find_documents_while_the_graph_grows() {
        let engine = std::sync::RwLock::new(index(field("euclidean", 16, "none"), &documents("floats", 0, 5_000, 1)));
        crate::engine::compact(&engine);
        let queries = documents("floats", 0, 10, 99);
        let growing = std::sync::atomic::AtomicBool::new(true);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..20 {
                    add(&mut engine.write().unwrap(), &documents("floats", round * 5_000, 5_000, round));
                    crate::engine::compact(&engine);
                }
                growing.store(false, std::sync::atomic::Ordering::Relaxed);
            });
            while growing.load(std::sync::atomic::Ordering::Relaxed) {
                let snapshot = engine.read().unwrap().snapshot();
                let recall = recall(&snapshot, &queries, None);
                assert!(recall >= 0.9, "{recall}");
            }
        });
        assert!(engine.read().unwrap().vectors.columns[0].is_connected());
    }

    /// The segments, and after merges the whole index, are not in the order of the vectors.
    #[test]
    fn an_index_sort_does_not_mix_up_vectors() {
        let definition = doc! {
            "mappings": {"fields": {"n": {"type": "number"}, "v": {"type": "knnVector", "dimensions": 2, "similarity": "euclidean"}}},
            "sort": {"n": -1},
        };
        let schema = Schema::from(&parse_stored(IndexKind::Search, &definition).unwrap());
        let engine = std::sync::RwLock::new(Engine::new("i", &definition).with_vectors(schema));
        for batch in 0..9 {
            let documents: Vec<_> =
                (batch * 400..batch * 400 + 400).map(|id| doc! {"_id": id, "n": id * 7919 % 997, "v": [id, 1]}).collect();
            add(&mut engine.write().unwrap(), &documents);
        }
        engine.write().unwrap().delete(&Bson::Int32(1234));
        let check = || {
            let engine = engine.read().unwrap().snapshot();
            let found = |id: i32, filter: Option<&Query>| {
                let vector = Vector::read(&bson!([id, 1])).unwrap().unwrap();
                let search = Search { field: 0, vector: &vector, candidates: Some(20), limit: 3, filter, average: false };
                ids(&engine, &engine.nearest(&search)).into_iter().map(|(id, _)| id).take(3).collect::<Vec<_>>()
            };
            assert_eq!(found(0, None)[0], 0);
            assert_eq!(found(1235, None)[0], 1235);
            assert!(!found(1234, None).contains(&1234));
            let documents = [5, 1234, 3599].into_iter().filter_map(|id| Some((engine.doc_of(&Bson::Int32(id))?, 1.0)));
            let mut documents: Vec<_> = documents.collect();
            documents.sort_by_key(|(doc, _)| *doc);
            assert_eq!(found(1234, Some(&Query::Nearest(documents, 3, Box::default()))), [5, 3599]);
        };
        check();
        crate::engine::compact(&engine);
        assert!(engine.read().unwrap().parts.len() < 8);
        check();
    }

    #[test]
    fn a_snapshot_keeps_its_vectors_while_the_index_is_rebuilt() {
        let engine = std::sync::RwLock::new(index(field("euclidean", 16, "none"), &documents("floats", 0, 6_000, 1)));
        crate::engine::compact(&engine);
        let snapshot = engine.read().unwrap().snapshot();
        let vector = Vector::read(documents("floats", 0, 1, 99)[0].get("v").unwrap()).unwrap().unwrap();
        let before = search(&snapshot, vector.clone(), Some(50), false);
        (0..5_990).for_each(|id| engine.write().unwrap().delete(&Bson::Int32(id)));
        crate::engine::compact(&engine);
        assert_eq!(search(&snapshot, vector.clone(), Some(50), false), before);
        assert_eq!(search(&engine.read().unwrap(), vector, Some(50), false).len(), 10);
    }
}
