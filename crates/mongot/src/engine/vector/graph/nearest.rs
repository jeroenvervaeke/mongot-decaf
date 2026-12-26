//! What a search of a graph finds and where it has been.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// How many times larger than the errors of the coarse distances the differences between the rows
/// that a search finds have to be.
const BLUR: f32 = 1.5;

pub type Row = u32;

/// By which form of the vectors rows are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Precision {
    /// The small form, if there is one. Vectors that are nearly the same can have the same one.
    Coarse,
    Full,
}

/// A row with how near it is. The nearest is the greatest; of two equally near, the first.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Near(pub f32, pub Row);

impl Eq for Near {}

impl Ord for Near {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0).then(other.1.cmp(&self.1))
    }
}

impl PartialOrd for Near {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A [`Near`] as one number in the same order, which a heap compares faster: the bits of the
/// distance as `f32::total_cmp` orders them, then the row turned around.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key(u64);

impl From<Near> for Key {
    #[inline]
    fn from(Near(near, row): Near) -> Self {
        let bits = near.to_bits().cast_signed();
        let ordered = (bits ^ ((bits >> 31).cast_unsigned() >> 1).cast_signed()).cast_unsigned() ^ (1 << 31);
        Self(u64::from(ordered) << 32 | u64::from(!row))
    }
}

impl From<Key> for Near {
    #[inline]
    fn from(Key(key): Key) -> Self {
        let [a, b, c, d, e, f, g, h] = key.to_be_bytes();
        let ordered = (u32::from_be_bytes([a, b, c, d]) ^ (1 << 31)).cast_signed();
        let bits = ordered ^ ((ordered >> 31).cast_unsigned() >> 1).cast_signed();
        Near(f32::from_bits(bits.cast_unsigned()), !u32::from_be_bytes([e, f, g, h]))
    }
}

/// The `limit` nearest of the rows it is shown.
pub struct Nearest {
    limit: usize,
    heap: BinaryHeap<Reverse<Key>>,
}

impl Nearest {
    pub fn new(limit: usize) -> Self {
        Self { limit, heap: BinaryHeap::new() }
    }

    /// Whether a row as near as this would be kept.
    #[inline]
    pub fn wants(&self, near: Near) -> bool {
        self.heap.len() < self.limit || self.heap.peek().is_some_and(|worst| Key::from(near) > worst.0)
    }

    /// The farthest row kept once there are `limit`: no row as far as that is wanted.
    pub fn floor(&self) -> Option<Near> {
        self.heap.peek().filter(|_| self.heap.len() >= self.limit).map(|worst| Near::from(worst.0))
    }

    #[inline]
    pub fn add(&mut self, near: Near) {
        let key = Key::from(near);
        if self.heap.len() < self.limit {
            self.heap.push(Reverse(key));
        } else if let Some(mut worst) = self.heap.peek_mut().filter(|worst| key > worst.0) {
            // One sift instead of a push and a pop.
            *worst = Reverse(key);
        }
    }

    /// The rows, nearest first.
    pub fn into_sorted(self) -> Vec<Near> {
        self.heap.into_sorted_vec().into_iter().map(|key| Near::from(key.0)).collect()
    }
}

/// Which rows a walk may return.
#[derive(Clone, Copy)]
pub struct Accept<'a> {
    /// The rows as a bit set.
    pub rows: &'a [u64],
    /// The share of the rows that are in it.
    pub share: f64,
}

impl Accept<'_> {
    #[inline]
    pub fn has(&self, row: Row) -> bool {
        self.rows.get(index(row) / 64).is_some_and(|word| word >> (row % 64) & 1 == 1)
    }
}

/// The rows that a walk has seen.
pub struct Visited {
    /// As a bit set, and in order.
    bits: Vec<u64>,
    rows: Vec<Row>,
}

impl Visited {
    pub fn new(rows: usize) -> Self {
        Self { bits: vec![0; rows / 64 + 1], rows: Vec::new() }
    }

    /// Adds a row. Gives whether it is new.
    #[inline]
    pub fn add(&mut self, row: Row) -> bool {
        let bit = 1_u64 << (row % 64);
        let new = self.bits.get_mut(index(row) / 64).is_some_and(|word| std::mem::replace(word, *word | bit) & bit == 0);
        if new {
            self.rows.push(row);
        }
        new
    }

    pub fn clear(&mut self) {
        for row in self.rows.drain(..) {
            self.bits.get_mut(index(row) / 64).into_iter().for_each(|word| *word = 0);
        }
    }
}

/// Whether the differences between rows, nearest to farthest, are so small that the error of their
/// coarse distances could have hidden nearer ones. `full` has the full distances of the same rows.
pub fn is_blurred(coarse: &[Near], full: &[Near]) -> bool {
    let errors = || coarse.iter().zip(full).map(|(coarse, full)| full.0 - coarse.0);
    // An error that all rows share, as that of the query, does not change their order.
    range(full.iter().map(|near| near.0)) < BLUR * range(errors())
}

fn range(values: impl Iterator<Item = f32> + Clone) -> f32 {
    values.clone().fold(f32::MIN, f32::max) - values.fold(f32::MAX, f32::min)
}

#[inline]
pub fn index(row: Row) -> usize {
    usize::try_from(row).unwrap_or(usize::MAX)
}
