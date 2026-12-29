//! The `near` query on numbers and dates: every document with a single value matches, and scores
//! by the distance of its value to an origin.

use super::columns::{Column, Layout};
use super::{Arity, Value, nearness};
use crate::engine::window::{EMPTY, FULL, Mask, WINDOW, insert, split};

/// A `near` query on one column.
pub struct Nearest<'a> {
    column: &'a Column,
    origin: Value,
    pivot: f64,
    pub boost: f32,
}

impl<'a> Nearest<'a> {
    /// `None` when the values of the column have no distance to the origin.
    pub fn new(column: &'a Column, origin: &Value, pivot: f64, boost: f32) -> Option<Self> {
        nearness(Arity::Single, column.value(0)?.as_ref(), origin, pivot)?;
        Some(Self { column, origin: origin.clone(), pivot, boost })
    }

    /// The number of matching documents, if it is known without looking for them.
    pub fn count(&self) -> Option<usize> {
        (self.column.unique && self.column.single).then_some(self.column.docs.len())
    }

    /// The matching documents in a window.
    pub fn docs(&self, window: usize) -> Mask {
        let entries = self.entries(window);
        if entries.len() == WINDOW && self.column.unique && self.column.single {
            return FULL;
        }
        let mut found = EMPTY;
        for (doc, arity) in entries.clone().filter_map(|entry| Some((self.column.docs.get(entry)?, self.column.arities.get(entry)?))) {
            if *arity == Arity::Single {
                insert(&mut found, split(*doc).1);
            }
        }
        found
    }

    /// Visits the documents in a window that score above `floor`.
    pub fn each(&self, window: usize, floor: f64, mut visit: impl FnMut(usize, f32)) {
        let entries = self.entries(window);
        let (keys, docs) = (self.column.keys.get(entries.clone()), self.column.docs.get(entries.clone()));
        let reach = self.reach(floor);
        for ((entry, key), doc) in entries.zip(keys.unwrap_or_default()).zip(docs.unwrap_or_default()) {
            if reach.contains(key) {
                let arity = self.column.arities.get(entry).copied().unwrap_or(Arity::Multiple);
                let near = self.column.value(entry).and_then(|value| nearness(arity, &value, &self.origin, self.pivot));
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::as_conversions,
                    reason = "the double score narrows to float, as in Lucene"
                )]
                let score = near.map(|near| (f64::from(self.boost) * near) as f32).filter(|score| f64::from(*score) > floor);
                score.into_iter().for_each(|score| visit(split(*doc).1, score));
            }
        }
    }

    /// The keys of the values close enough to the origin to score above `floor`, and a few more.
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "a distance beyond every integer covers every integer")]
    fn reach(&self, floor: f64) -> std::ops::RangeInclusive<i64> {
        // From `boost * pivot / (pivot + distance) > floor`, with room for rounding.
        let farthest = self.pivot * (f64::from(self.boost) / floor - 1.0) * 1.000_001 + 1.0;
        let everything = i64::MIN..=i64::MAX;
        let origin = if let Value::Date(date) = self.origin { Some((date, 0.0)) } else { self.origin.number() };
        match (self.column.layout, origin) {
            _ if floor <= 0.0 => everything,
            (Layout::Double, Some((_, origin))) => {
                let farthest = farthest + origin.abs() * 1e-12;
                Value::Double(origin - farthest).key()..=Value::Double(origin + farthest).key()
            }
            (_, Some((origin, _))) => origin.saturating_sub(farthest as i64)..=origin.saturating_add(farthest as i64),
            _ => everything,
        }
    }

    fn entries(&self, window: usize) -> std::ops::Range<usize> {
        let start = |window: usize| self.column.docs.partition_point(|doc| split(*doc).0 < window);
        start(window)..start(window + 1)
    }
}
