//! The bridges of a graph: extra links to rows that the links leave out of reach.

use std::sync::atomic::{AtomicU32, Ordering};

use rayon::prelude::*;

use super::{Accept, Graph, Precision, Row, UPPER_BEAM, Visited, index};

impl Graph {
    /// Puts a bridge to every row the bottom layer does not reach, from a near row that it does
    /// reach. Pruning, and rows added at the same time, can leave a row or a whole group of them
    /// without a link from the others. Pruning leaves bridges alone.
    pub(super) fn connect(&self, near: &impl Fn(Row, Row, Precision) -> f32) {
        let is_reached = |reached: &[u64], row: Row| Accept { rows: reached, share: 1.0 }.has(row);
        let mut reached = vec![0_u64; self.rows / 64 + 1];
        self.entry().into_iter().for_each(|entry| self.reach(entry, &mut reached));
        for row in (0..self.rows).filter_map(|row| Row::try_from(row).ok()) {
            if is_reached(&reached, row) {
                continue;
            }
            let parents = self.search(
                (self.build_beam, self.build_beam),
                &|other, precision| near(row, other, precision),
                &|_| (),
                Some(Accept { rows: &reached, share: 1.0 }),
            );
            // When every near row has a bridge already, any other row is better than none.
            let others = (0..self.rows).filter_map(|other| Row::try_from(other).ok()).filter(|other| is_reached(&reached, *other));
            if self.bridge(parents.iter().map(|near| near.1).chain(others), row) {
                self.reach(row, &mut reached);
            }
        }
    }

    /// Puts a bridge to every row of the upper layers that a search for it does not come near to, from
    /// the rows where that search ends. A group of rows can have links from far rows only, which a
    /// search does not pass.
    pub(super) fn mend(&self, near: &(impl Fn(Row, Row, Precision) -> f32 + Sync)) {
        self.layers.first().into_par_iter().flatten().for_each(|row| {
            let to_row = |other: Row| near(*row, other, Precision::Coarse);
            let (sum, count) = self.neighbours(*row, 0).fold((0.0, 0.0), |(sum, count), other| (sum + to_row(other), count + 1.0));
            let mut visited = Visited::new(self.rows);
            let starts = self.starts(&mut visited, &to_row);
            // A walk from the row itself ends at least as near as that.
            if count == 0.0 || starts.iter().any(|near| near.1 == *row && near.0 >= sum / count) {
                return;
            }
            let found = self.search_layer(&mut visited, &starts, UPPER_BEAM, 0, &to_row, None);
            if found.first().is_none_or(|nearest| nearest.0 < sum / count) {
                self.bridge(found.iter().map(|near| near.1), *row);
            }
        });
    }

    /// Puts a bridge to a row from the first of `parents` that has none yet, if there is one.
    fn bridge(&self, mut parents: impl Iterator<Item = Row>, row: Row) -> bool {
        let free = |bridge: &AtomicU32| bridge.compare_exchange(0, row + 1, Ordering::Relaxed, Ordering::Relaxed).is_ok();
        // Under the lock of the parent, so that a copy of the graph sees all of a change or none.
        parents.any(|parent| {
            parent != row && {
                let _guard = self.lock(parent);
                self.list(parent, 0).last().is_some_and(free)
            }
        })
    }

    /// Marks the rows that a walk over the bottom layer reaches from a row.
    fn reach(&self, from: Row, reached: &mut [u64]) {
        let mut pending = vec![from];
        while let Some(row) = pending.pop() {
            let bit = 1_u64 << (row % 64);
            if reached.get_mut(index(row) / 64).is_some_and(|word| std::mem::replace(word, *word | bit) & bit == 0) {
                pending.extend(self.neighbours(row, 0));
            }
        }
    }
}

#[cfg(test)]
impl Graph {
    /// How many rows a walk over the bottom layer reaches from the entry point.
    pub fn reachable(&self) -> usize {
        let mut reached = vec![0; self.rows / 64 + 1];
        self.entry().into_iter().for_each(|entry| self.reach(entry, &mut reached));
        reached.iter().map(|word| word.count_ones() as usize).sum()
    }
}
