//! A hierarchical navigable small world graph (Malkov and Yashunin) over the rows of a field, with
//! the parameters Lucene builds it with.
//!
//! The graph only knows row numbers. A caller gives it how near two rows are, or a query and a
//! row, as a number that is greater for what is nearer. A clone shares the links: rows join the
//! graph while queries walk it, and no query waits for that.

mod links;
mod nearest;

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use rayon::prelude::*;

use super::blocks::BLOCK;
use links::{Block, bottom_width, diverse, mix, read, write};
pub use nearest::{Accept, Near, Nearest, Precision, Row, is_blurred};
use nearest::{Visited, index};

/// An upper layer with at most this many rows is looked at as a whole. A walk could miss a group of
/// rows that few links lead to.
const SCANNED: usize = 1_000;
/// A graph with fewer rows than this is checked for rows without a way to them at every change.
const SMALL: usize = 200_000;
/// How many locks the rows share for changes of their links.
const LOCKS: usize = 1 << 12;
/// The share of accepted rows below which a walk looks through rejected rows instead of at them.
const SPARSE: f64 = 0.4;
/// The least beam of a walk with so few accepted rows.
const SPARSE_BEAM: usize = 200;
/// How many rows of an upper layer the search of the next one starts from. With only the nearest
/// row, as in Lucene, a walk misses some groups of vectors in a large graph, where Lucene would
/// walk a graph per segment.
const UPPER_BEAM: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Graph {
    /// `hnswOptions.maxEdges`: the links of a row per layer, twice as many on the bottom layer.
    links: usize,
    /// `hnswOptions.numEdgeCandidates`: the beam that finds the links of a new row.
    build_beam: usize,
    blocks: Arc<Vec<Arc<Block>>>,
    /// The rows from 0 on that are in the graph.
    rows: usize,
    /// The rows of every layer above the bottom one.
    layers: Arc<Vec<Vec<Row>>>,
    /// How many rows there were when every row was last seen to be reachable.
    connected: usize,
    /// Shared by all clones for changes of links.
    #[serde(skip, default = "new_locks")]
    locks: Arc<Vec<Mutex<()>>>,
}

impl Graph {
    pub fn new(links: usize, build_beam: usize) -> Self {
        Self { links: links.max(2), build_beam, blocks: Arc::default(), rows: 0, layers: Arc::default(), connected: 0, locks: new_locks() }
    }

    /// The number of rows in the graph: every row below it.
    pub fn len(&self) -> usize {
        self.rows
    }

    /// A copy of the graph as it is now, that later changes of links do not reach. Every lock is
    /// taken, in order, so no list changes while it is copied. Links to rows that clones of the
    /// graph added are left out.
    pub fn frozen(&self) -> Self {
        let _guards = self.hold();
        self.copy()
    }

    /// Whether the other graph is a clone of this one.
    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.locks, &other.locks)
    }

    /// Adds the rows from `len()` up to `rows`, in parallel.
    /// `prefetch` gets a row ready to be compared with a new one coarsely.
    pub fn extend(&mut self, rows: usize, near: &(impl Fn(Row, Row, Precision) -> f32 + Sync), prefetch: &(impl Fn(Row) + Sync)) {
        let first = self.rows;
        let blocks = Arc::make_mut(&mut self.blocks);
        while blocks.len() * BLOCK < rows {
            let start = blocks.len() * BLOCK;
            blocks.push(Arc::new(Block::new(start, self.links)));
        }
        self.rows = rows;
        // The rows of the highest layers join first, so that every other row finds its way through
        // them. Within a layer the order is scattered: rows that arrive sorted and join side by side
        // in parallel would not find the neighbours that join at the same time.
        let top = |row: &Row| self.top_layer(*row);
        let mut order: Vec<Row> = (first..rows).filter_map(|row| Row::try_from(row).ok()).collect();
        order.sort_unstable_by_key(|row| (Reverse(top(row)), mix(u64::from(!*row))));
        let upper = order.partition_point(|row| top(row) > 0);
        let groups: Vec<(usize, Vec<Row>)> =
            order.chunk_by(|a, b| top(a) == top(b)).map(|group| (group.first().map_or(0, top), group.to_vec())).collect();
        for (top, group) in groups {
            let layers = Arc::make_mut(&mut self.layers);
            layers.resize_with(layers.len().max(top), Vec::new);
            layers.iter_mut().take(top).for_each(|layer| layer.extend(&group));
            group.par_iter().for_each(|new| self.insert(*new, near, prefetch));
        }
        // The rows that joined first did not find those of their own group that came later, and
        // searches start from them.
        order.par_iter().take(upper).for_each(|row| self.insert(*row, near, prefetch));
        // This takes long for a large graph, so it waits until there are an eighth more rows.
        if rows < SMALL || rows - self.connected > self.connected / 8 {
            self.connect(near);
            self.mend(near);
            self.connected = rows;
        }
    }

    /// The `count` accepted rows nearest to a query that a beam of `beam` finds, nearest first.
    /// `near` is how near a row is to the query, and `prefetch` gets a row ready to be compared
    /// with it coarsely.
    pub fn search(
        &self,
        (count, beam): (usize, usize),
        near: &impl Fn(Row, Precision) -> f32,
        prefetch: &impl Fn(Row),
        accept: Option<Accept<'_>>,
    ) -> Vec<Near> {
        let mut visited = Visited::new(self.rows);
        let found = self.walk(&mut visited, beam.max(count), &Prefetched(|row| near(row, Precision::Coarse), prefetch), accept);
        // Only the nearest are read in full.
        let nearest = found.get(..count).unwrap_or(&found);
        self.settle(&mut visited, nearest, count, near, accept).0
    }

    /// The search with one precision.
    fn walk(&self, visited: &mut Visited, count: usize, near: &impl Measure, accept: Option<Accept<'_>>) -> Vec<Near> {
        let mut nearest = Vec::new();
        for layer in (1..=self.lowest_scanned()).rev() {
            nearest = self.look(visited, &nearest, UPPER_BEAM, layer, near);
        }
        if nearest.is_empty() {
            nearest.extend(self.entry().map(|entry| Near(near.near(entry), entry)));
        }
        self.search_layer(visited, &nearest, count, 0, near, accept)
    }

    /// One of the rows of the highest layer.
    fn entry(&self) -> Option<Row> {
        let highest = self.layers.iter().rev().find_map(|layer| layer.first().copied());
        highest.or((self.rows > 0).then_some(0))
    }

    /// The layer that a search starts in.
    fn lowest_scanned(&self) -> usize {
        self.layers.iter().position(|rows| rows.len() <= SCANNED).map_or(self.layers.len(), |above| above + 1)
    }

    /// The `beam` rows of an upper layer nearest to a vector, nearest first. `above` is what was
    /// found in the layer above.
    fn look(&self, visited: &mut Visited, above: &[Near], beam: usize, layer: usize, near: &impl Measure) -> Vec<Near> {
        match self.layers.get(layer - 1) {
            Some(rows) if rows.len() <= SCANNED || above.is_empty() => {
                let mut nearest = Nearest::new(beam);
                rows.iter().for_each(|row| nearest.add(Near(near.near(*row), *row)));
                nearest.into_sorted()
            }
            _ => self.search_layer(visited, above, beam, layer, near, None),
        }
    }

    fn top_layer(&self, row: Row) -> usize {
        self.blocks.get(index(row) / BLOCK).map_or(0, |block| block.upper_of(index(row) % BLOCK).len() / (self.links + 1))
    }

    /// The list of the links of a row in a layer.
    #[inline]
    fn list(&self, row: Row, layer: usize) -> &[AtomicU32] {
        let Some(block) = self.blocks.get(index(row) / BLOCK) else {
            return &[];
        };
        let (own, width) = if layer == 0 {
            (block.bottom.as_slice(), bottom_width(self.links))
        } else {
            (block.upper_of(index(row) % BLOCK), self.links + 1)
        };
        let at = if layer == 0 { index(row) % BLOCK } else { layer - 1 };
        own.get(at * width..(at + 1) * width).unwrap_or_default()
    }

    /// The links of a row in a layer, and its bridge, to rows that this clone of the graph has.
    #[inline]
    fn neighbours(&self, row: Row, layer: usize) -> impl Iterator<Item = Row> {
        let list = self.list(row, layer);
        let bridge = list.last().filter(|_| layer == 0).and_then(|bridge| bridge.load(Ordering::Relaxed).checked_sub(1));
        read(list).chain(bridge).filter(|row| index(*row) < self.rows)
    }

    /// The best-first search of one layer: the `beam` nearest accepted rows, nearest first.
    fn search_layer(
        &self,
        visited: &mut Visited,
        entries: &[Near],
        beam: usize,
        layer: usize,
        near: &impl Measure,
        accept: Option<Accept<'_>>,
    ) -> Vec<Near> {
        visited.clear();
        let mut visit = |row: Row| visited.add(row);
        let accepts = |row: Row| accept.is_none_or(|accept| accept.has(row));
        let sparse = accept.filter(|accept| accept.share < SPARSE);
        // Paths through rejected rows are fewer, which a wider beam makes up for.
        let mut found = Nearest::new(if sparse.is_some() { (beam + beam / 2).max(SPARSE_BEAM) } else { beam });
        let mut candidates: BinaryHeap<Near> = entries.iter().copied().filter(|near| visit(near.1)).collect();
        candidates.iter().filter(|near| accepts(near.1)).for_each(|near| found.add(*near));
        let (mut next, mut rejected) = (Vec::new(), Vec::new());
        while let Some(candidate) = candidates.pop() {
            if !found.wants(candidate) {
                break;
            }
            next.clear();
            rejected.clear();
            for row in self.neighbours(candidate.1, layer).filter(|row| visit(*row)) {
                let through = sparse.is_some_and(|accept| !accept.has(row));
                if through { rejected.push(row) } else { next.push(row) }
            }
            // As in ACORN, a rejected row is not looked at, but rows behind it are, until there
            // are as many as a row has links.
            for row in &rejected {
                if next.len() >= 2 * self.links {
                    break;
                }
                next.extend(self.neighbours(*row, layer).filter(|behind| accepts(*behind) && visit(*behind)));
            }
            // The rows are far apart in memory: their loads overlap when all are asked for first.
            next.iter().for_each(|row| near.prefetch(*row));
            for row in &next {
                let near = Near(near.near(*row), *row);
                if found.wants(near) {
                    candidates.push(near);
                    if accepts(*row) {
                        found.add(near);
                    }
                }
            }
        }
        found.into_sorted()
    }

    /// Puts what a search of the bottom layer found in the order of the full vectors. When the
    /// coarse ones could not tell these rows apart, the search goes on from there with the full
    /// ones. Also gives which of them was enough.
    fn settle(
        &self,
        visited: &mut Visited,
        found: &[Near],
        beam: usize,
        near: &impl Fn(Row, Precision) -> f32,
        accept: Option<Accept<'_>>,
    ) -> (Vec<Near>, Precision) {
        let full = |row| near(row, Precision::Full);
        let mut settled: Vec<Near> = found.iter().map(|near| Near(full(near.1), near.1)).collect();
        if is_blurred(found, &settled) {
            return (self.search_layer(visited, &settled, beam, 0, &full, accept), Precision::Full);
        }
        settled.sort_unstable_by(|a, b| b.cmp(a));
        (settled, Precision::Coarse)
    }

    /// Links a new row into every layer it is in.
    fn insert(&self, new: Row, near: &(impl Fn(Row, Row, Precision) -> f32 + Sync), prefetch: &impl Fn(Row)) {
        let top = self.top_layer(new);
        let to_new = Prefetched(|row: Row| near(new, row, Precision::Coarse), prefetch);
        let (mut visited, mut nearest) = (Visited::new(self.rows), Vec::new());
        for layer in (0..=top.max(self.lowest_scanned())).rev() {
            let beam = if layer > top { UPPER_BEAM } else { self.build_beam };
            if layer > 0 {
                nearest = self.look(&mut visited, &nearest, beam, layer, &to_new);
            } else {
                let entry = self.entry().filter(|_| nearest.is_empty()).map(|entry| Near(to_new.near(entry), entry));
                nearest.extend(entry);
                nearest = self.search_layer(&mut visited, &nearest, beam, 0, &to_new, None);
            }
            if layer > top {
                continue;
            }
            let mut precision = Precision::Coarse;
            if layer == 0 {
                (nearest, precision) = self.settle(&mut visited, &nearest, beam, &|row, precision| near(new, row, precision), None);
            }
            let near = |a: Row, b: Row| near(a, b, precision);
            nearest = nearest.iter().filter(|near| near.1 != new).map(|other| Near(near(new, other.1), other.1)).collect();
            nearest.sort_unstable_by(|a, b| b.cmp(a));
            let chosen = diverse(&nearest, self.links, &near);
            // Others may have linked to the new row already.
            self.relink(new, layer, &near, &chosen);
            for neighbour in chosen {
                self.relink(neighbour.1, layer, &near, &[Near(neighbour.0, new)]);
            }
        }
    }

    /// Every lock, so that no link changes until they are dropped. Each change of links holds one
    /// lock at a time, so taking them in order cannot deadlock.
    fn hold(&self) -> Vec<std::sync::MutexGuard<'_, ()>> {
        self.locks.iter().map(|lock| lock.lock().unwrap_or_else(PoisonError::into_inner)).collect()
    }

    fn copy(&self) -> Self {
        let blocks = self.blocks.iter().map(|block| Arc::new(block.copied(self.links, self.rows))).collect();
        Self { blocks: Arc::new(blocks), locks: new_locks(), ..self.clone() }
    }

    fn lock(&self, row: Row) -> Option<std::sync::MutexGuard<'_, ()>> {
        self.locks.get(index(row) % LOCKS).map(|lock| lock.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Adds links to a row in one layer. When there are too many, the best stay.
    fn relink(&self, row: Row, layer: usize, near: &impl Fn(Row, Row) -> f32, added: &[Near]) {
        let limit = if layer == 0 { 2 * self.links } else { self.links };
        let list = self.list(row, layer);
        let _guard = self.lock(row);
        let old: Vec<Row> = read(list).collect();
        let added = added.iter().filter(|near| !old.contains(&near.1));
        if old.len() + added.clone().count() <= limit {
            let links: Vec<Row> = old.iter().copied().chain(added.map(|near| near.1)).collect();
            return write(list, &links);
        }
        let mut links: Vec<Near> = old.iter().map(|other| Near(near(row, *other), *other)).chain(added.copied()).collect();
        links.sort_unstable_by(|a, b| b.cmp(a));
        let links: Vec<Row> = diverse(&links, limit, near).iter().map(|near| near.1).collect();
        write(list, &links);
    }

    /// Puts a bridge to every row the bottom layer does not reach, from a near row that it does
    /// reach. Pruning, and rows added at the same time, can leave a row or a whole group of them
    /// without a link from the others. Pruning leaves bridges alone.
    fn connect(&self, near: &impl Fn(Row, Row, Precision) -> f32) {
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
    fn mend(&self, near: &(impl Fn(Row, Row, Precision) -> f32 + Sync)) {
        self.layers.first().into_par_iter().flatten().for_each(|row| {
            let to_row = |other: Row| near(*row, other, Precision::Coarse);
            let (sum, count) = self.neighbours(*row, 0).fold((0.0, 0.0), |(sum, count), other| (sum + to_row(other), count + 1.0));
            let found = self.walk(&mut Visited::new(self.rows), UPPER_BEAM, &to_row, None);
            if count > 0.0 && found.first().is_none_or(|nearest| nearest.0 < sum / count) {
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

/// The locks of a new graph, or of one read from a file.
fn new_locks() -> Arc<Vec<Mutex<()>>> {
    Arc::new((0..LOCKS).map(|_| Mutex::default()).collect())
}

/// How near rows are to what a search looks for.
trait Measure {
    fn near(&self, row: Row) -> f32;

    /// Gets a row ready to be measured soon.
    fn prefetch(&self, _row: Row) {}
}

impl<F: Fn(Row) -> f32> Measure for F {
    fn near(&self, row: Row) -> f32 {
        self(row)
    }
}

/// A measure with a way to get a row ready for it.
struct Prefetched<F, P>(F, P);

impl<F: Fn(Row) -> f32, P: Fn(Row)> Measure for Prefetched<F, P> {
    fn near(&self, row: Row) -> f32 {
        (self.0)(row)
    }

    fn prefetch(&self, row: Row) {
        (self.1)(row);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
impl Graph {
    /// How many rows a walk over the bottom layer reaches from the entry point.
    pub fn reachable(&self) -> usize {
        let mut reached = vec![0; self.rows / 64 + 1];
        self.entry().into_iter().for_each(|entry| self.reach(entry, &mut reached));
        reached.iter().map(|word| word.count_ones() as usize).sum()
    }
}
