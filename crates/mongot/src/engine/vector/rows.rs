//! The vectors of one element type of a field, with the graph that finds the nearest of them.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use rayon::prelude::*;

use super::blocks::Blocks;
pub use super::element::Element;
use super::graph::{Accept, Graph, Near, Nearest, Precision, Row, is_blurred};
use super::kernels;
use super::schema::Field;
use super::stored::Vectors;
use crate::definition::VectorSimilarity;
use crate::engine::load;

/// The number of a document version, counted over the life of an index. Merges do not change it.
pub type Serial = u64;

/// A field gets a graph from this many vectors on. A scan of fewer is fast enough.
const GRAPH_ROWS: usize = 5_000;
/// Rows join the graph when this many wait. Until then every search looks at them.
const GRAPH_BATCH: usize = 500;
/// The most rows that join in one step, so that other work on the index gets its turn.
const GRAPH_STEP: usize = 50_000;
/// A walk of the graph with a filter looks at about this many rows per row it returns. When the
/// filter accepts fewer rows than that, looking at all of those takes less time.
const ROWS_PER_CANDIDATE: usize = 30;
/// A walk looks for at least this many rows. It costs little, and a few more find the last of the
/// nearest rows more often.
const LEAST_BEAM: usize = 64;
/// Lucene writes the vectors of a field to a new segment about every this many bytes of them, at
/// mongot's default `ramBufferSizeMb` for a heap of a few GB, and walks the graph of every segment
/// with a beam of `numCandidates`. The one graph here is walked with a beam as wide as those
/// together: where neighbours are hard to tell apart, as among random vectors of many dimensions,
/// what a walk finds grows with its beam, and a beam of `numCandidates` finds far fewer.
const SEGMENT_BYTES: usize = 32 << 20;
/// Lucene's `TieredMergePolicy` merges segments of about the same size once there are this many.
const SEGMENTS_PER_TIER: usize = 10;
/// Rows of deleted documents are dropped when there are more than this, and a third of all.
const REMOVABLE: usize = 1_000;
/// The least rows that are worth a thread of their own.
pub(super) const SCAN: usize = 2_048;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "T: Element + Serialize", deserialize = "T: Element + Deserialize<'de>"))]
pub struct Rows<T> {
    pub data: Vectors<T>,
    /// The squared length of every vector.
    pub norms: Blocks<f32>,
    /// The coarse form of every vector with its scale. Candidates are found with it, because most
    /// of the time of a search goes into reading vectors from memory. No score depends on it.
    pub(super) coarse: Blocks<i8>,
    pub(super) scales: Blocks<f32>,
    /// The document version of every vector, in ascending order.
    pub serials: Blocks<Serial>,
    /// For scalar quantization, the codes of every vector, and their correction with the position
    /// of the quantizer that made them.
    pub codes: Blocks<u8>,
    pub corrections: Blocks<(f32, usize)>,
    /// The vectors of deleted documents, as a bit set.
    pub(super) dead: Arc<Vec<u64>>,
    pub(super) deletions: usize,
    pub(super) graph: Graph,
    /// Rows that only grew since they were made share it; a copy without the deleted rows has
    /// another one. A saved index writes only the values of the rows that are new in a generation.
    #[serde(skip, default = "next_generation")]
    pub(super) generation: u64,
}

/// A number no other rows of this process have.
fn next_generation() -> u64 {
    static GENERATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    GENERATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl<T: Element> Rows<T> {
    /// No vectors, for rows of `width` elements and of `codes` codes.
    pub fn new(width: usize, codes: usize, field: &Field) -> Self {
        let is_coarse = field.graph.is_some() && T::coarse(&[]).is_some();
        Self {
            coarse: Blocks::new(if is_coarse { width } else { 0 }),
            scales: Blocks::new(usize::from(is_coarse)),
            codes: Blocks::new(codes),
            corrections: Blocks::new(codes.min(1)),
            data: Vectors::new(width),
            norms: Blocks::new(1),
            serials: Blocks::new(1),
            dead: Arc::default(),
            deletions: 0,
            graph: field.graph.map_or(Graph::new(0, 0), |options| Graph::new(options.links, options.build_beam)),
            generation: next_generation(),
        }
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Adds a vector; `codes` and `correction` are empty without scalar quantization.
    pub fn push(&mut self, serial: Serial, vector: &[T], codes: &[u8], correction: &[(f32, usize)]) {
        if self.len().is_multiple_of(64) {
            Arc::make_mut(&mut self.dead).push(0);
        }
        if let Some((coarse, scale)) = T::coarse(vector).filter(|_| self.has_coarse()) {
            self.coarse.push(&coarse);
            self.scales.push(&[scale]);
        }
        self.data.push(vector);
        self.norms.push(&[T::norm(vector)]);
        self.serials.push(&[serial]);
        self.codes.push(codes);
        self.corrections.push(correction);
    }

    /// Adds a row of others as it is, but for the numbers of its document and of its quantizer,
    /// which count from `first` and `quantizer`.
    pub fn copy(&mut self, others: &Self, row: usize, first: Serial, quantizer: usize) {
        if self.len().is_multiple_of(64) {
            Arc::make_mut(&mut self.dead).push(0);
        }
        self.data.push(&others.data.row_to_copy(row));
        self.norms.push(others.norms.row(row));
        self.coarse.push(others.coarse.row(row));
        self.scales.push(others.scales.row(row));
        self.codes.push(others.codes.row(row));
        others.serials.get(row).into_iter().for_each(|serial| self.serials.push(&[first + serial]));
        let correction = others.corrections.get(row).map(|(correction, own)| (*correction, quantizer + own));
        self.corrections.push(correction.as_slice());
    }

    /// The rows of a document version.
    pub fn of(&self, serial: Serial) -> std::ops::Range<usize> {
        let before = |wanted: Serial| {
            let (mut low, mut high) = (0, self.len());
            while low < high {
                let middle = usize::midpoint(low, high);
                if self.serials.get(middle).is_some_and(|own| *own < wanted) { low = middle + 1 } else { high = middle }
            }
            low
        };
        before(serial)..before(serial + 1)
    }

    /// Takes the vectors of a deleted document out of every later search.
    pub fn delete(&mut self, serial: Serial) {
        for row in self.of(serial) {
            let word = Arc::make_mut(&mut self.dead).get_mut(row / 64);
            word.into_iter().for_each(|word| *word |= 1 << (row % 64));
            self.deletions += 1;
        }
    }

    /// The rows that a search may return, as a bit set; `None` for all of them. `matching` has the
    /// rows that the filter of the search accepts.
    pub fn accepted(&self, matching: Option<&[u64]>) -> Option<Vec<u64>> {
        match matching {
            Some(matching) => Some(matching.iter().zip(self.dead.iter()).map(|(matching, dead)| matching & !dead).collect()),
            None if self.deletions == 0 => None,
            None => Some(self.dead.iter().map(|dead| !dead).collect()),
        }
    }

    /// How many documents have an accepted row.
    pub fn documents(&self, matching: Option<&[u64]>) -> usize {
        let accepted = self.accepted(matching);
        let rows = (0..self.len()).filter(|row| accepted.as_ref().is_none_or(|accepted| bit(accepted, *row)));
        let mut serials: Vec<Serial> = rows.filter_map(|row| self.serials.get(row).copied()).collect();
        serials.dedup();
        serials.len()
    }

    fn has_coarse(&self) -> bool {
        self.scales.width() > 0
    }

    /// How near two rows are.
    #[inline]
    fn between(&self, similarity: VectorSimilarity, a: usize, b: usize, precision: Precision) -> f32 {
        let scale = self.scales.get(a).copied().unwrap_or_default();
        self.near(similarity, &self.data.row(a), (self.coarse.row(a), scale), self.norm(a), b, precision)
    }

    /// How near a vector is to a row: by the coarse form of both, if that is enough and the rows
    /// have one.
    #[inline]
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "an approximation")]
    fn near(
        &self,
        similarity: VectorSimilarity,
        vector: &[T],
        (coarse, scale): (&[i8], f32),
        norm: f32,
        row: usize,
        precision: Precision,
    ) -> f32 {
        let Some(own) = self.scales.get(row).filter(|_| precision == Precision::Coarse) else {
            let near = T::near(similarity, vector, &self.data.row(row));
            return if similarity == VectorSimilarity::Cosine { near / (norm * self.norm(row)).sqrt() } else { near };
        };
        let dot = kernels::simd::dot_coarse(coarse, self.coarse.row(row)) as f32 * scale * own;
        match similarity {
            VectorSimilarity::DotProduct => dot,
            VectorSimilarity::Cosine => dot / (norm * self.norm(row)).sqrt(),
            VectorSimilarity::Euclidean => 2.0 * dot - norm - self.norm(row),
        }
    }

    /// Gets what a coarse comparison with a row reads ready: its coarse form, its scale and its
    /// norm, which lie apart in memory.
    #[inline]
    fn prefetch(&self, row: usize) {
        kernels::prefetch(self.coarse.row(row));
        kernels::prefetch(self.scales.row(row));
        kernels::prefetch(self.norms.row(row));
    }

    #[inline]
    fn norm(&self, row: usize) -> f32 {
        self.norms.get(row).copied().unwrap_or(1.0)
    }

    /// About the `count` accepted rows nearest to a query, and a few more. `None` when there are
    /// so few rows that the caller does better to score all of them.
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "an estimate")]
    pub fn nearest(&self, similarity: VectorSimilarity, query: &[T], count: usize, accepted: Option<&[u64]>) -> Option<Vec<Near>> {
        let linked = self.graph.len();
        let allowed = accepted.map_or(self.len(), |rows| rows.iter().map(|word| index(word.count_ones())).sum());
        if linked == 0 || allowed <= 2 * count {
            return None;
        }
        let (coarse, scale) = T::coarse(query).unwrap_or_default();
        let norm = T::norm(query);
        let near = |row: usize, precision| self.near(similarity, query, (&coarse, scale), norm, row, precision);
        // The nearest of a range of rows.
        let look = |rows: std::ops::Range<usize>, count: usize| {
            let found = scan(rows.clone(), accepted, count, |row| near(row, Precision::Coarse));
            let full: Vec<Near> = found.iter().map(|found| Near(near(index(found.1), Precision::Full), found.1)).collect();
            if is_blurred(&found, &full) { scan(rows, accepted, count, |row| near(row, Precision::Full)) } else { full }
        };
        if allowed <= count * ROWS_PER_CANDIDATE {
            return Some(look(0..self.len(), 2 * count));
        }
        let accept = accepted.map(|rows| Accept { rows, share: allowed as f64 / self.len() as f64 });
        let prefetch = |row| self.prefetch(index(row));
        let least = count.max(LEAST_BEAM);
        let beam = least * self.segments(linked);
        // On the threads that other queries leave free, as Lucene walks segments at once.
        let mut found =
            self.graph.search_spread((least, beam), load::threads(), &|row, precision| near(index(row), precision), &prefetch, accept);
        found.extend(look(linked..self.len(), count));
        Some(found)
    }

    /// How many segments Lucene would walk for the first `rows` rows.
    fn segments(&self, rows: usize) -> usize {
        (rows * self.data.width() * T::SIZE).div_ceil(SEGMENT_BYTES).clamp(1, SEGMENTS_PER_TIER)
    }

    /// Whether rows wait to join the graph.
    fn waits(&self, field: &Field) -> bool {
        field.graph.is_some() && self.len() >= GRAPH_ROWS && self.len() - self.graph.len() >= GRAPH_BATCH
    }

    fn is_mostly_deleted(&self) -> bool {
        self.deletions > REMOVABLE && self.deletions * 3 > self.len()
    }

    /// Whether `upkeep` has work to do.
    pub fn needs_upkeep(&self, field: &Field) -> bool {
        self.is_mostly_deleted() || self.waits(field)
    }

    /// Work that keeps searches fast, if there is any: rows that wait join the graph, or the rows
    /// of deleted documents are left out of a copy. It takes long and needs only a clone.
    pub fn upkeep(&self, field: &Field) -> Option<Upkeep<T>> {
        if self.is_mostly_deleted() {
            let rows = Self::new(self.data.width(), self.codes.width(), field);
            let mut upkeep = Upkeep { rows, origin: self.graph.clone(), seen: 0, dead: Arc::default() };
            upkeep.follow(self);
            // The copy replaces the rows once its graph has as many of them.
            while upkeep.rows.waits(field) {
                upkeep.rows.link(field);
            }
            return Some(upkeep);
        }
        let mut rows = self.clone();
        self.waits(field).then(|| {
            rows.link(field);
            Upkeep { rows, origin: self.graph.clone(), seen: self.len(), dead: self.dead.clone() }
        })
    }

    /// Adds waiting rows to the graph.
    fn link(&mut self, field: &Field) {
        let end = self.len().min(self.graph.len() + GRAPH_STEP);
        let mut graph = self.graph.clone();
        let prefetch = |row| self.prefetch(index(row));
        graph.extend(end, &|a, b, precision| self.between(field.similarity, index(a), index(b), precision), &prefetch);
        self.graph = graph;
    }

    #[cfg(test)]
    pub fn graph(&self) -> &Graph {
        &self.graph
    }
}

/// Rows after `Rows::upkeep`, and what they know of the rows they were made from.
#[derive(Debug)]
pub struct Upkeep<T> {
    rows: Rows<T>,
    /// The graph of the original rows, to recognize them by.
    origin: Graph,
    /// The rows and the deletions that are taken into account.
    seen: usize,
    dead: Arc<Vec<u64>>,
}

impl<T: Element> Upkeep<T> {
    /// Takes over what happened to the original rows since the last call.
    pub fn follow(&mut self, current: &Rows<T>) {
        if self.rows.graph.is_same(&self.origin) {
            self.rows = Rows { graph: self.rows.graph.clone(), ..current.clone() };
            return;
        }
        let gone = std::mem::replace(&mut self.dead, current.dead.clone());
        for (at, (now, then)) in current.dead.iter().zip(gone.iter()).enumerate().filter(|(_, (now, then))| now != then) {
            for row in (0..64).filter(|bit| (now & !then) >> bit & 1 == 1).map(|bit| at * 64 + bit).filter(|row| *row < self.seen) {
                current.serials.get(row).into_iter().for_each(|serial| self.rows.delete(*serial));
            }
        }
        for row in (self.seen..current.len()).filter(|row| !bit(&current.dead, *row)) {
            self.rows.copy(current, row, 0, 0);
        }
        self.seen = current.len();
    }

    /// Replaces the original rows, unless other rows took their place. Gives back what is to be
    /// freed, which takes time.
    pub fn replace(mut self, current: &mut Rows<T>) -> Rows<T> {
        if !current.graph.is_same(&self.origin) {
            return self.rows;
        }
        self.follow(current);
        std::mem::replace(current, self.rows)
    }
}

/// The `count` accepted rows that `near` finds nearest, in no order. When other queries run, the
/// rows are shared out over fewer threads.
pub fn scan(rows: std::ops::Range<usize>, accepted: Option<&[u64]>, count: usize, near: impl Fn(usize) -> f32 + Sync) -> Vec<Near> {
    in_parts(rows, |part| {
        let mut nearest = Nearest::new(count);
        for row in part.filter(|row| accepted.is_none_or(|accepted| bit(accepted, *row))) {
            nearest.add(Near(near(row), Row::try_from(row).unwrap_or(Row::MAX)));
        }
        nearest.into_sorted()
    })
}

/// What [`scan`] finds when `near` scores the values of rows: they are read in the order they
/// are stored ([`Vectors::scan`]). A row whose values cannot be read is left out.
pub fn scan_values<T: Element>(
    data: &Vectors<T>,
    rows: std::ops::Range<usize>,
    accepted: Option<&[u64]>,
    count: usize,
    near: impl Fn(usize, &[T]) -> f32 + Sync,
) -> Vec<Near> {
    in_parts(rows, |part| {
        let mut nearest = Nearest::new(count);
        let is_accepted = |row: usize| accepted.is_none_or(|accepted| bit(accepted, row));
        data.scan(part, is_accepted, |row, values| nearest.add(Near(near(row, values), Row::try_from(row).unwrap_or(Row::MAX))));
        nearest.into_sorted()
    })
}

/// What `part` finds in each part of `rows`, a part per thread that is free.
fn in_parts(rows: std::ops::Range<usize>, part: impl Fn(std::ops::Range<usize>) -> Vec<Near> + Sync) -> Vec<Near> {
    let parts = load::threads().min(rows.len() / SCAN).max(1);
    let of = |part: usize| rows.start + rows.len() * part / parts;
    if parts == 1 {
        part(rows.clone())
    } else {
        (0..parts).into_par_iter().flat_map_iter(|number| part(of(number)..of(number + 1))).collect()
    }
}

#[inline]
pub(super) fn bit(words: &[u64], row: usize) -> bool {
    words.get(row / 64).is_some_and(|word| word >> (row % 64) & 1 == 1)
}

pub fn index(number: u32) -> usize {
    usize::try_from(number).unwrap_or(usize::MAX)
}

#[cfg(test)]
#[path = "rows_tests.rs"]
mod tests;
