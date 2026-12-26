//! One walk of the bottom layer on several threads. Lucene walks the graph of every segment on a
//! thread of the concurrent search pool (`AbstractKnnVectorQuery.rewrite`); here the threads walk
//! one graph, each from its own share of the entries, and share which rows were seen and what was
//! found.

use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use rayon::prelude::*;

use super::{Accept, Graph, Key, Measure, Near, Nearest, Precision, Prefetched, Row, SPARSE, Visited, index};
use crate::engine::load;

/// How many candidates a thread looks at before it passes what it found to the others. With
/// every candidate, the threads waited for each other more than they walked.
const SHARED_EVERY: usize = 8;

impl Graph {
    /// What [`Graph::search`] finds, with the walk of the bottom layer on up to `threads` of the
    /// threads for the segments of a query. A walk through a filter that rejects most rows stays
    /// on one thread: a thread could find too few accepted rows to know which are far.
    pub fn search_spread(
        &self,
        (count, beam): (usize, usize),
        threads: usize,
        near: &(impl Fn(Row, Precision) -> f32 + Sync),
        prefetch: &(impl Fn(Row) + Sync),
        accept: Option<Accept<'_>>,
    ) -> Vec<Near> {
        if threads <= 1 || accept.is_some_and(|accept| accept.share < SPARSE) {
            return self.search((count, beam), near, prefetch, accept);
        }
        let coarse = Prefetched(|row| near(row, Precision::Coarse), prefetch);
        let mut visited = Visited::new(self.rows);
        let starts = self.starts(&mut visited, &coarse);
        // A thread without an entry would have nothing to walk from.
        let threads = threads.min(starts.len()).max(1);
        let found = self.walk_together(&starts, beam.max(count), threads, &coarse, accept);
        // Only the nearest are read in full.
        let nearest = found.get(..count).unwrap_or(&found);
        // Each is read from memory in full: the threads share them out.
        let settled = load::segments(|| nearest.par_iter().map(|found| Near(near(found.1, Precision::Full), found.1)).collect());
        self.settle(&mut visited, (nearest, settled), count, near, accept).0
    }

    /// The best-first search of the bottom layer, as `search_layer`, by threads that each follow
    /// the candidates they found themselves. A row is looked at by one thread only, and each
    /// thread passes over the rows that are farther than the `beam` nearest that all found so far.
    fn walk_together(
        &self,
        entries: &[Near],
        beam: usize,
        threads: usize,
        near: &(impl Measure + Sync),
        accept: Option<Accept<'_>>,
    ) -> Vec<Near> {
        let seen: Vec<AtomicU64> = (0..self.rows / 64 + 1).map(|_| AtomicU64::new(0)).collect();
        let visit = |row: Row| {
            let bit = 1_u64 << (row % 64);
            // A read first: most rows were seen, and a write takes the word from the other threads.
            seen.get(index(row) / 64)
                .is_some_and(|word| word.load(Ordering::Relaxed) & bit == 0 && word.fetch_or(bit, Ordering::Relaxed) & bit == 0)
        };
        let accepts = |row: Row| accept.is_none_or(|accept| accept.has(row));
        let found = Mutex::new(Nearest::new(beam));
        let walk = |thread: usize| {
            let own = entries.iter().skip(thread).step_by(threads).copied();
            let mut candidates: BinaryHeap<Key> = own.filter(|near| visit(near.1)).map(Key::from).collect();
            let mut pending: Vec<Near> = candidates.iter().map(|key| Near::from(*key)).filter(|near| accepts(near.1)).collect();
            let (mut next, mut floor) = (Vec::new(), None);
            let wanted = |near: Near, floor: Option<Near>| floor.is_none_or(|floor| near > floor);
            for turn in 0.. {
                if turn % SHARED_EVERY == 0 {
                    floor = share(&found, &mut pending);
                }
                // The floor only rises: a candidate below an old one is not wanted either.
                let Some(candidate) = candidates.pop().map(Near::from).filter(|candidate| wanted(*candidate, floor)) else {
                    break;
                };
                next.clear();
                next.extend(self.neighbours(candidate.1, 0).filter(|row| visit(*row)));
                // The rows are far apart in memory: their loads overlap when all are asked for first.
                next.iter().for_each(|row| near.prefetch(*row));
                for row in &next {
                    let near = Near(near.near(*row), *row);
                    if wanted(near, floor) {
                        candidates.push(Key::from(near));
                        if accepts(*row) {
                            pending.push(near);
                        }
                    }
                }
            }
            share(&found, &mut pending);
        };
        load::segments(|| (0..threads).into_par_iter().for_each(walk));
        found.into_inner().unwrap_or_else(PoisonError::into_inner).into_sorted()
    }
}

/// Adds what a thread found to what all found, and gives the floor of that.
fn share(found: &Mutex<Nearest>, pending: &mut Vec<Near>) -> Option<Near> {
    let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
    pending.drain(..).for_each(|near| found.add(near));
    found.floor()
}
