//! The walk of the bottom layer for a query on several threads. Lucene walks the graph of every
//! segment on a thread of the concurrent search pool (`AbstractKnnVectorQuery.rewrite`); here one
//! walk goes in steps. A step takes the nearest candidates, gathers the rows they link to that no
//! step has seen, and shares the measuring of those rows out over the threads. What a step finds
//! depends only on the steps before it, so a query finds the same rows on any number of threads.

use std::collections::BinaryHeap;

use rayon::prelude::*;

use super::{Accept, Graph, Key, Measure, Near, Nearest, Precision, Prefetched, Row, SPARSE, Visited, measured};
use crate::engine::load;

/// How many candidates a step follows. Fewer would leave the threads too little to share; more
/// would follow candidates that one at a time would have been passed over.
const STEP: usize = 16;
/// The fewest rows worth giving a thread of their own.
const SHARE: usize = 32;
impl Graph {
    /// What [`Graph::search`] finds, with the walk of the bottom layer and the full measuring of
    /// what it finds on up to `threads` of the threads for the segments of a query. A walk through
    /// a filter that rejects most rows goes as [`Graph::search`] does.
    pub fn search_spread(
        &self,
        (count, beam): (usize, usize),
        threads: usize,
        near: &(impl Fn(Row, Precision) -> f32 + Sync),
        prefetch: &(impl Fn(Row) + Sync),
        accept: Option<Accept<'_>>,
    ) -> Vec<Near> {
        if accept.is_some_and(|accept| accept.share < SPARSE) {
            return self.search((count, beam), near, prefetch, accept);
        }
        let coarse = Prefetched(|row| near(row, Precision::Coarse), prefetch);
        let mut visited = Visited::new(self.rows);
        let starts = self.starts(&mut visited, &coarse);
        let mut walk = || {
            let mut found = self.walk_in_steps(&mut visited, &starts, beam.max(count), threads, &coarse, accept);
            // Only the nearest are read in full.
            found.truncate(count);
            let rows: Vec<Row> = found.iter().map(|found| found.1).collect();
            let settled = measure(&rows, threads, &|row| near(row, Precision::Full));
            (found, settled)
        };
        let (found, settled) = if threads > 1 { load::segments(walk) } else { walk() };
        self.settle(&mut visited, (&found, settled), count, near, accept).0
    }

    /// The best-first search of the bottom layer, as `search_layer`, in steps of `STEP` candidates.
    fn walk_in_steps(
        &self,
        visited: &mut Visited,
        entries: &[Near],
        beam: usize,
        threads: usize,
        near: &(impl Measure + Sync),
        accept: Option<Accept<'_>>,
    ) -> Vec<Near> {
        visited.clear();
        let accepts = |row: Row| accept.is_none_or(|accept| accept.has(row));
        let mut found = Nearest::new(beam);
        let mut candidates: BinaryHeap<Key> = entries.iter().copied().filter(|near| visited.add(near.1)).map(Key::from).collect();
        candidates.iter().map(|key| Near::from(*key)).filter(|near| accepts(near.1)).for_each(|near| found.add(near));
        let (mut followed, mut next) = (Vec::with_capacity(STEP), Vec::new());
        loop {
            followed.clear();
            while followed.len() < STEP
                && let Some(candidate) = candidates.peek().map(|key| Near::from(*key)).filter(|candidate| found.wants(*candidate))
            {
                candidates.pop();
                crate::engine::vector::kernels::prefetch(self.list(candidate.1, 0));
                followed.push(candidate.1);
            }
            if followed.is_empty() {
                break;
            }
            next.clear();
            for candidate in &followed {
                next.extend(self.neighbours(*candidate, 0).filter(|row| visited.add(*row)));
            }
            for near in measure(&next, threads, near) {
                if found.wants(near) {
                    candidates.push(Key::from(near));
                    if accepts(near.1) {
                        found.add(near);
                    }
                }
            }
        }
        found.into_sorted()
    }
}

/// How near each of `rows` is, in their order, measured on up to `threads` threads.
fn measure(rows: &[Row], threads: usize, near: &(impl Measure + Sync)) -> Vec<Near> {
    let share = rows.len().div_ceil(threads.max(1)).max(SHARE);
    if threads > 1 && rows.len() > share {
        let shares: Vec<Vec<Near>> = rows.par_chunks(share).map(|rows| measured(rows, near).collect()).collect();
        shares.concat()
    } else {
        measured(rows, near).collect()
    }
}
