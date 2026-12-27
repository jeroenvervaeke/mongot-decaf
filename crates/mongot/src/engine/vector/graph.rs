//! A hierarchical navigable small world graph (Malkov and Yashunin) over the rows of a field, with
//! the parameters Lucene builds it with.
//!
//! The graph only knows row numbers. A caller gives it how near two rows are, or a query and a
//! row, as a number that is greater for what is nearer. A clone shares the links: rows join the
//! graph while queries walk it, and no query waits for that.

mod bridges;
mod links;
mod nearest;
mod spread;

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use rayon::prelude::*;

use super::blocks::BLOCK;
use links::{Block, Selection, bottom_width, diverse, diverse_again, mix, read, selection, write};
pub use nearest::{Accept, Near, Nearest, Precision, Row, is_blurred};
use nearest::{Key, Visited, index};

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
/// How many rows ahead of the one measured are asked for from memory. Their loads overlap with
/// each other and with the work on the rows before them; with all rows asked for first, the work
/// waited until every load had at least started.
const AHEAD: usize = 4;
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
        self.settle(&mut visited, (nearest, in_full(nearest, near)), count, near, accept).0
    }

    /// The search with one precision.
    fn walk(&self, visited: &mut Visited, count: usize, near: &impl Measure, accept: Option<Accept<'_>>) -> Vec<Near> {
        let starts = self.starts(visited, near);
        self.search_layer(visited, &starts, count, 0, near, accept)
    }

    /// The rows that the search of the bottom layer starts from, nearest first.
    fn starts(&self, visited: &mut Visited, near: &impl Measure) -> Vec<Near> {
        let mut nearest = Vec::new();
        for layer in (1..=self.lowest_scanned()).rev() {
            nearest = self.look(visited, &nearest, UPPER_BEAM, layer, near);
        }
        if nearest.is_empty() {
            nearest.extend(self.entry().map(|entry| Near(near.near(entry), entry)));
        }
        nearest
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
                measured(rows, near).for_each(|near| nearest.add(near));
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
        let mut candidates: BinaryHeap<Key> = entries.iter().copied().filter(|near| visit(near.1)).map(Key::from).collect();
        candidates.iter().map(|key| Near::from(*key)).filter(|near| accepts(near.1)).for_each(|near| found.add(near));
        let (mut next, mut rejected) = (Vec::new(), Vec::new());
        while let Some(candidate) = candidates.pop().map(Near::from) {
            if !found.wants(candidate) {
                break;
            }
            next.clear();
            rejected.clear();
            if let Some(after) = candidates.peek().map(|key| Near::from(*key)) {
                super::kernels::prefetch(self.list(after.1, layer));
            }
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
            for near in measured(&next, near) {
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

    /// Puts what a search of the bottom layer found in the order of the full vectors, which
    /// `settled` has for the same rows. When the coarse ones could not tell these rows apart, the
    /// search goes on from there with the full ones. Also gives which of them was enough.
    fn settle(
        &self,
        visited: &mut Visited,
        (found, mut settled): (&[Near], Vec<Near>),
        beam: usize,
        near: &impl Fn(Row, Precision) -> f32,
        accept: Option<Accept<'_>>,
    ) -> (Vec<Near>, Precision) {
        let full = |row| near(row, Precision::Full);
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
                let near = |row, precision| near(new, row, precision);
                let (settled, settled_by) = self.settle(&mut visited, (&nearest, in_full(&nearest, &near)), beam, &near, None);
                // Found by the coarse distances, nearest first, unless the full ones were needed.
                if settled_by == Precision::Full {
                    (nearest, precision) = (settled, Precision::Full);
                }
            }
            let near = |a: Row, b: Row| near(a, b, precision);
            nearest.retain(|near| near.1 != new);
            let chosen = diverse(&nearest, self.links, &near);
            // Others may have linked to the new row already.
            self.relink(new, layer, (&near, precision), &chosen);
            for neighbour in chosen {
                self.relink(neighbour.1, layer, (&near, precision), &[Near(neighbour.0, new)]);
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

    /// Adds links to a row in one layer. When there are too many, the best stay. What was chosen
    /// of the coarse distances is kept with the links, so that the next time only the new links
    /// need to be compared with it.
    fn relink(&self, row: Row, layer: usize, (near, precision): (&impl Fn(Row, Row) -> f32, Precision), added: &[Near]) {
        let limit = if layer == 0 { 2 * self.links } else { self.links };
        let list = self.list(row, layer);
        let _guard = self.lock(row);
        let (old, selection): (Vec<Row>, _) = (read(list).collect(), selection(list));
        let added = added.iter().filter(|near| !old.contains(&near.1));
        if old.len() + added.clone().count() <= limit {
            let links: Vec<Row> = old.iter().copied().chain(added.map(|near| near.1)).collect();
            return write(list, &links, selection);
        }
        let is_coarse = precision == Precision::Coarse;
        let known = |at: usize| selection.of(at).filter(|_| is_coarse);
        let mut links: Vec<(Near, Option<bool>)> =
            old.iter().enumerate().map(|(at, other)| (Near(near(row, *other), *other), known(at))).collect();
        links.extend(added.map(|near| (*near, None)));
        links.sort_unstable_by_key(|link| Reverse(link.0));
        let (links, known): (Vec<Near>, Vec<Option<bool>>) = links.into_iter().unzip();
        let (links, chosen) = diverse_again(&links, &known, limit, near);
        let selection = if is_coarse { Selection { chosen, checked: links.len() } } else { Selection::default() };
        write(list, &links.iter().map(|near| near.1).collect::<Vec<_>>(), selection);
    }
}

/// The rows with their full distances.
fn in_full(found: &[Near], near: &impl Fn(Row, Precision) -> f32) -> Vec<Near> {
    found.iter().map(|found| Near(near(found.1, Precision::Full), found.1)).collect()
}

/// How near each of `rows` is, in their order, with the rows `AHEAD` of it asked for from memory:
/// the rows are far apart in memory.
fn measured<'a>(rows: &'a [Row], near: &'a impl Measure) -> impl Iterator<Item = Near> + 'a {
    rows.iter().take(AHEAD).for_each(|row| near.prefetch(*row));
    rows.iter().enumerate().map(move |(at, row)| {
        if let Some(ahead) = rows.get(at + AHEAD) {
            near.prefetch(*ahead);
        }
        Near(near.near(*row), *row)
    })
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
