//! The vectors of one field, and how they are scored: raw, or through the codes of a quantized
//! field in the stages of the reference's vector formats.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use super::blocks::Blocks;
use super::quantize::{Quantized, Quantizer};
use super::rows::{Element, Rows, Serial, Upkeep, index, scan, scan_values};
use super::schema::Field;
use super::together::{Ask, Passes};
use super::{Search, Vector, kernels};
use crate::definition::{Quantization, VectorSimilarity};

/// This many vectors that are added together get one quantizer.
const LARGE_GROUP: usize = 100;

/// A score with the row it belongs to.
type Scored = (f32, usize);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Column {
    pub(super) floats: Rows<f32>,
    pub(super) bytes: Rows<i8>,
    pub(super) bits: Rows<u8>,
    /// Scalar quantization: a quantizer per segment of documents that were indexed together.
    pub(super) quantizers: Arc<Vec<Quantizer>>,
}

/// Work that was done on a clone of one kind of rows.
pub enum Change {
    Floats(Upkeep<f32>),
    Bytes(Upkeep<i8>),
    Bits(Upkeep<u8>),
}

/// A vector of a document, with the segment Lucene would put the document in.
pub struct Added {
    pub serial: Serial,
    pub segment: usize,
    pub vector: Vector,
}

impl Column {
    pub fn new(field: &Field) -> Self {
        let codes = if field.quantization == Quantization::Scalar { field.dimensions } else { 0 };
        Self {
            floats: Rows::new(field.dimensions, codes, field),
            bytes: Rows::new(field.dimensions, 0, field),
            bits: Rows::new(field.dimensions.div_ceil(8), 0, field),
            quantizers: Arc::default(),
        }
    }

    /// Stores the vectors the field accepts (`IndexableFieldFactory.addKnnVectorField`) of
    /// documents that were indexed together.
    pub fn add(&mut self, field: &Field, vectors: impl Iterator<Item = Added>) {
        let mut floats = Vec::new();
        for Added { serial, segment, vector } in vectors {
            if vector.dimensions() != field.dimensions || (field.similarity == VectorSimilarity::Cosine && vector.is_zero()) {
                continue;
            }
            match vector {
                Vector::Float(values) => floats.push((serial, segment, values)),
                Vector::Int8(values) if field.quantization != Quantization::Scalar => self.bytes.push(serial, &values, &[], &[]),
                Vector::Bit(bytes) if field.quantization == Quantization::None && field.similarity == VectorSimilarity::Euclidean => {
                    self.bits.push(serial, &bytes, &[], &[]);
                }
                Vector::Float16(_) | Vector::Int8(_) | Vector::Bit(_) => {}
            }
        }
        if field.quantization != Quantization::Scalar {
            return floats.iter().for_each(|(serial, _, values)| self.floats.push(*serial, values, &[], &[]));
        }
        // A large group is one segment of its own, as the segments of a busy index are large.
        let large = floats.len() >= LARGE_GROUP;
        let mut segments: BTreeMap<usize, Vec<&[f32]>> = BTreeMap::new();
        floats.iter_mut().for_each(|(_, segment, _)| *segment = if large { 0 } else { *segment });
        floats.iter().for_each(|(_, segment, values)| segments.entry(*segment).or_default().push(values));
        let quantizers = Arc::make_mut(&mut self.quantizers);
        let first = quantizers.len();
        quantizers.extend(segments.values().map(|rows| Quantizer::fit(rows, field.dimensions, field.similarity)));
        let position: HashMap<usize, usize> = segments.into_keys().zip(first..).collect();
        for (serial, segment, values) in &floats {
            let own = position.get(segment).copied().unwrap_or_default();
            if let Some(quantizer) = quantizers.get(own) {
                let (codes, correction) = quantizer.quantize(values, field.similarity);
                self.floats.push(*serial, values, &codes, &[(correction, own)]);
            }
        }
    }

    /// Adds the vectors of another column, whose documents are numbered from `first` on here.
    pub fn append(&mut self, other: &Self, first: Serial) {
        let quantizer = self.quantizers.len();
        if !other.quantizers.is_empty() {
            Arc::make_mut(&mut self.quantizers).extend_from_slice(&other.quantizers);
        }
        (0..other.floats.len()).for_each(|row| self.floats.copy(&other.floats, row, first, quantizer));
        (0..other.bytes.len()).for_each(|row| self.bytes.copy(&other.bytes, row, first, 0));
        (0..other.bits.len()).for_each(|row| self.bits.copy(&other.bits, row, first, 0));
    }

    pub fn delete(&mut self, serial: Serial) {
        self.floats.delete(serial);
        self.bytes.delete(serial);
        self.bits.delete(serial);
    }

    pub fn needs_upkeep(&self, field: &Field) -> bool {
        self.floats.needs_upkeep(field) || self.bytes.needs_upkeep(field) || self.bits.needs_upkeep(field)
    }

    /// Work that keeps searches of the column fast, if there is any (`Rows::upkeep`).
    pub fn upkeep(&self, field: &Field) -> Option<Change> {
        let floats = self.floats.upkeep(field).map(Change::Floats);
        floats.or_else(|| self.bytes.upkeep(field).map(Change::Bytes)).or_else(|| self.bits.upkeep(field).map(Change::Bits))
    }

    /// Takes over what happened to the column since the work began.
    pub fn follow(&self, change: &mut Change) {
        match change {
            Change::Floats(upkeep) => upkeep.follow(&self.floats),
            Change::Bytes(upkeep) => upkeep.follow(&self.bytes),
            Change::Bits(upkeep) => upkeep.follow(&self.bits),
        }
    }

    /// Puts finished work in place. Gives back the former rows, because freeing them takes time.
    pub fn install(&mut self, change: Change) -> Box<dyn Send> {
        match change {
            Change::Floats(upkeep) => Box::new(upkeep.replace(&mut self.floats)),
            Change::Bytes(upkeep) => Box::new(upkeep.replace(&mut self.bytes)),
            Change::Bits(upkeep) => Box::new(upkeep.replace(&mut self.bits)),
        }
    }

    /// The document of every vector of the element type of `vector`.
    pub fn serials(&self, vector: &Vector) -> &Blocks<Serial> {
        match vector {
            Vector::Float(_) | Vector::Float16(_) => &self.floats.serials,
            Vector::Int8(_) => &self.bytes.serials,
            Vector::Bit(_) => &self.bits.serials,
        }
    }

    /// How many documents have an accepted vector of the element type of `vector`.
    pub fn searched(&self, vector: &Vector, matching: Option<&[u64]>) -> usize {
        match vector {
            Vector::Float(_) | Vector::Float16(_) => self.floats.documents(matching),
            Vector::Int8(_) => self.bytes.documents(matching),
            Vector::Bit(_) => self.bits.documents(matching),
        }
    }

    /// Whether a document has a vector of the element type of `vector`.
    pub fn has(&self, vector: &Vector, serial: Serial) -> bool {
        let rows = match vector {
            Vector::Float(_) | Vector::Float16(_) => self.floats.of(serial),
            Vector::Int8(_) => self.bytes.of(serial),
            Vector::Bit(_) => self.bits.of(serial),
        };
        !rows.is_empty()
    }

    /// The documents whose vectors score highest, best first, among the rows that `matching` has.
    /// An exact search of floats scans the rows in a pass of `passes`; `rows` names them there.
    pub fn search(
        &self,
        field: &Field,
        search: &Search<'_>,
        matching: Option<&[u64]>,
        passes: (&Passes, (u64, usize)),
    ) -> Vec<(f32, Serial)> {
        match search.vector {
            Vector::Float(query) => self.search_floats(field, query, search, matching, passes),
            Vector::Int8(query) => {
                let near = |_, values: &[i8]| score_bytes(field.similarity, query, values);
                let found = find(field, search, &self.bytes, query, matching, near, Reads::Values);
                documents(field, search, &self.bytes, found, |row| near(row, &self.bytes.data.row(row)))
            }
            Vector::Bit(query) => {
                let near = |_, values: &[u8]| score_bits(query, values);
                let found = find(field, search, &self.bits, query, matching, near, Reads::Values);
                documents(field, search, &self.bits, found, |row| near(row, &self.bits.data.row(row)))
            }
            Vector::Float16(_) => Vec::new(),
        }
    }

    /// Scores float vectors: raw for an exact search or a field without quantization, through
    /// the codes otherwise.
    fn search_floats(
        &self,
        field: &Field,
        query: &[f32],
        search: &Search<'_>,
        matching: Option<&[u64]>,
        (passes, named): (&Passes, (u64, usize)),
    ) -> Vec<(f32, Serial)> {
        let (rows, query_norm) = (&self.floats, f32::norm(query));
        let raw = |row: &[f32], norm: f32| score_floats(field.similarity, query, query_norm, row, norm);
        let bulk_norm = kernels::simd::bulk_dot(query, query);
        let bulk_near = |_, values: &[f32]| score_in_bulk(field.similarity, query, bulk_norm, values);
        let near = |row: usize, values: &[f32]| raw(values, rows.norms.get(row).copied().unwrap_or_default());
        let bulk = |row: usize| bulk_near(row, &rows.data.row(row));
        let score = |row: usize| near(row, &rows.data.row(row));
        match (field.quantization, search.candidates) {
            (Quantization::None, Some(_)) => {
                let found = find(field, search, rows, query, matching, bulk_near, Reads::Values);
                // An average is computed after the search, one vector at a time.
                if search.average { documents(field, search, rows, found, score) } else { documents(field, search, rows, found, bulk) }
            }
            (_, None) => {
                let (similarity, owned, keep) = (field.similarity, query.to_vec(), if field.nested { usize::MAX } else { search.limit });
                let scorer = Box::new(move |row: &[f32], norm: f32| score_floats(similarity, &owned, query_norm, row, norm));
                let ask = Ask { rows: named, score: scorer, accepted: rows.accepted(matching), keep };
                let found = passes.scan(ask, rows).iter().map(|near| (near.0, index(near.1))).collect();
                documents(field, search, rows, best(found, keep), score)
            }
            (Quantization::Scalar, Some(_)) => {
                let queries: Vec<OnceLock<Quantized>> = self.quantizers.iter().map(|_| OnceLock::new()).collect();
                let score = |row: usize| {
                    let found = rows.corrections.get(row).and_then(|(correction, quantizer)| {
                        let (query_codes, quantizer) = (queries.get(*quantizer)?, self.quantizers.get(*quantizer)?);
                        let query_codes = query_codes.get_or_init(|| quantizer.quantize(query, field.similarity));
                        Some(quantizer.score(field.similarity, query_codes, rows.codes.row(row), *correction))
                    });
                    found.unwrap_or(f32::MIN)
                };
                let found = find(field, search, rows, query, matching, |row, _| score(row), Reads::Nothing);
                documents(field, search, rows, found, score)
            }
            // `BinaryQuantizedVectorRescorer`: the nearest by the sign of every value, then the
            // best of those against the signs as vectors of +1 and -1, then against the vectors.
            // A graph finds the nearest by the vectors, which the signs would only choose from
            // less well.
            (Quantization::Binary, Some(candidates)) => {
                let (query_signs, keep) = (signs(query), (search.limit * candidates).isqrt());
                let accepted = rows.accepted(matching);
                if let Some(nearest) = walk(field, rows, query, candidates, accepted.as_deref(), score) {
                    return documents(field, search, rows, best(nearest, keep), score);
                }
                let by_signs = |_, values: &[f32]| score_bits(&query_signs, &signs(values));
                let nearest = best(all(rows, accepted.as_deref(), candidates, by_signs, Reads::Values), candidates);
                let dequantized = |(_, row): &Scored| {
                    let vector: Vec<f32> = rows.data.row(*row).iter().map(|value| if *value > 0.0 { 1.0 } else { -1.0 }).collect();
                    (raw(&vector, f32::norm(&vector)), *row)
                };
                let rescored = best(nearest.iter().map(dequantized).collect(), keep);
                let scored = best(rescored.iter().map(|(_, row)| (score(*row), *row)).collect(), usize::MAX);
                documents(field, search, rows, scored, score)
            }
        }
    }
}

/// The rows that score highest, best first: as many as an approximate search has candidates or
/// an exact one has to return.
fn find<T: Element>(
    field: &Field,
    search: &Search<'_>,
    rows: &Rows<T>,
    query: &[T],
    matching: Option<&[u64]>,
    score: impl Fn(usize, &[T]) -> f32 + Sync,
    reads: Reads,
) -> Vec<Scored> {
    let accepted = rows.accepted(matching);
    let keep = search.candidates.unwrap_or(if field.nested { usize::MAX } else { search.limit });
    let of_row = |row: usize| match reads {
        Reads::Values => score(row, &rows.data.row(row)),
        Reads::Nothing => score(row, &[]),
    };
    let walked = search.candidates.and_then(|count| walk(field, rows, query, count, accepted.as_deref(), of_row));
    let found = walked.unwrap_or_else(|| all(rows, accepted.as_deref(), keep, score, reads));
    best(found, keep)
}

/// Whether a score reads the values of the rows, or only other columns.
#[derive(Debug, Clone, Copy)]
enum Reads {
    Values,
    Nothing,
}

/// What the graph finds among the accepted rows, if it is of use (`Rows::nearest`).
fn walk<T: Element>(
    field: &Field,
    rows: &Rows<T>,
    query: &[T],
    count: usize,
    accepted: Option<&[u64]>,
    score: impl Fn(usize) -> f32,
) -> Option<Vec<Scored>> {
    let nearest = rows.nearest(field.similarity, query, count, accepted)?;
    Some(nearest.iter().map(|near| (score(index(near.1)), index(near.1))).collect())
}

/// The accepted rows that score highest, `keep` per thread.
fn all<T: Element>(
    rows: &Rows<T>,
    accepted: Option<&[u64]>,
    keep: usize,
    score: impl Fn(usize, &[T]) -> f32 + Sync,
    reads: Reads,
) -> Vec<Scored> {
    let found = match reads {
        Reads::Values => scan_values(&rows.data, 0..rows.len(), accepted, keep, score),
        Reads::Nothing => scan(0..rows.len(), accepted, keep, |row| score(row, &[])),
    };
    found.iter().map(|near| (near.0, index(near.1))).collect()
}

/// The documents of rows, best first. In Lucene's block join, a parent scores as the best or the
/// average of all its children.
fn documents<T: Element>(
    field: &Field,
    search: &Search<'_>,
    rows: &Rows<T>,
    found: Vec<Scored>,
    score: impl Fn(usize) -> f32,
) -> Vec<(f32, Serial)> {
    // A lost row has no values to score: it is never a hit.
    let serial = |(_, row): &Scored| rows.serials.get(*row).copied().filter(|_| rows.data.is_readable(*row));
    if !field.nested {
        return found.iter().filter_map(|hit| Some((hit.0, serial(hit)?))).collect();
    }
    let parents: BTreeSet<Serial> = found.iter().filter_map(serial).collect();
    let combined = |parent: &Serial| {
        let scores = rows.of(*parent).filter(|row| rows.data.is_readable(*row)).map(&score);
        let (highest, sum, count) =
            scores.fold((f32::MIN, 0.0, 0.0), |(highest, sum, count), score| (score.max(highest), sum + score, count + 1.0));
        (if search.average { sum / count } else { highest }, *parent)
    };
    best(parents.iter().map(combined).collect(), usize::MAX)
}

/// The `count` highest scores, best first; equal scores in the order of their documents.
fn best<D: Ord>(mut hits: Vec<(f32, D)>, count: usize) -> Vec<(f32, D)> {
    let order = |a: &(f32, D), b: &(f32, D)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
    if count < hits.len() {
        hits.select_nth_unstable_by(count, order);
        hits.truncate(count);
    }
    hits.sort_unstable_by(order);
    hits
}

/// `VectorSimilarityFunction.compare` for floats; the norms are the squared
/// lengths.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Lucene narrows the cosine to float")]
fn score_floats(similarity: VectorSimilarity, query: &[f32], query_norm: f32, row: &[f32], row_norm: f32) -> f32 {
    match similarity {
        VectorSimilarity::Euclidean => 1.0 / (1.0 + kernels::simd::square_distance(query, row)),
        VectorSimilarity::DotProduct => unit_interval(kernels::simd::dot(query, row)),
        VectorSimilarity::Cosine => {
            let norms = f64::from(query_norm) * f64::from(row_norm);
            unit_interval((f64::from(kernels::simd::cosine_dot(query, row)) / norms.sqrt()) as f32)
        }
    }
}

/// The score of a candidate of an approximate search. Lucene scores those several at a time, with
/// kernels that add up in another order (`MemorySegmentBulkVectorOps`).
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Lucene narrows the cosine to float")]
fn score_in_bulk(similarity: VectorSimilarity, query: &[f32], query_norm: f32, row: &[f32]) -> f32 {
    let dot = || kernels::simd::bulk_dot(query, row);
    match similarity {
        VectorSimilarity::Euclidean => 1.0 / (1.0 + kernels::simd::bulk_square_distance(query, row)),
        VectorSimilarity::DotProduct => unit_interval(dot()),
        VectorSimilarity::Cosine => {
            let norms = f64::from(query_norm) * f64::from(kernels::simd::bulk_dot(row, row));
            unit_interval((f64::from(dot()) / norms.sqrt()) as f32)
        }
    }
}

fn unit_interval(similarity: f32) -> f32 {
    ((1.0 + similarity) / 2.0).max(0.0)
}

/// `VectorSimilarityFunction.compare` for int8 vectors.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "Lucene scores integer distances in float"
)]
fn score_bytes(similarity: VectorSimilarity, query: &[i8], row: &[i8]) -> f32 {
    match similarity {
        VectorSimilarity::Euclidean => 1.0 / (1.0 + kernels::simd::square_distance_i8(query, row) as f32),
        VectorSimilarity::DotProduct => 0.5 + kernels::simd::dot_i8(query, row) as f32 / (query.len() * (1 << 15)) as f32,
        VectorSimilarity::Cosine => {
            let norms = f64::from(kernels::simd::dot_i8(query, query)) * f64::from(kernels::simd::dot_i8(row, row));
            (1.0 + (f64::from(kernels::simd::dot_i8(query, row)) / norms.sqrt()) as f32) / 2.0
        }
    }
}

/// `VectorSearchUtil.bitSimilarity`: the share of equal bits.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "the reference divides the bit counts in float")]
fn score_bits(query: &[u8], row: &[u8]) -> f32 {
    let bits = query.len() * 8;
    (bits as f32 - kernels::simd::hamming(query, row) as f32) / bits as f32
}

/// `BinaryQuantizer`: one bit per value, set when the value is positive, most significant first.
fn signs(vector: &[f32]) -> Vec<u8> {
    let pack = |values: &[f32]| values.iter().enumerate().fold(0_u8, |byte, (bit, value)| byte | (u8::from(*value > 0.0) << (7 - bit)));
    vector.chunks(8).map(pack).collect()
}

#[cfg(test)]
impl Column {
    pub fn rows(&self) -> usize {
        self.floats.len() + self.bytes.len() + self.bits.len()
    }

    /// Whether a walk of each graph reaches every row.
    pub fn is_connected(&self) -> bool {
        let graphs = [self.floats.graph(), self.bytes.graph(), self.bits.graph()];
        graphs.iter().all(|graph| graph.reachable() == graph.len())
    }
}
