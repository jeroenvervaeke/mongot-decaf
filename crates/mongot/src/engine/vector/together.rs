//! Exact searches of float vectors that run at the same time read the vectors once, together. A
//! scan of many vectors waits on memory, not on arithmetic, so one pass that scores each vector for
//! several searches while it is in the cache takes about as long as a pass for one.
//!
//! A search waits for the pass that runs, if one does, and the next pass scores every search of the
//! same rows that waited. Each search keeps its own query, rows and kernel, so its scores and hits
//! are those that it finds alone.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rayon::prelude::*;

use super::graph::{Near, Nearest, Row};
use super::rows::{Rows, SCAN, bit};
use crate::engine::load;

/// The most searches that one pass scores.
const MOST: usize = 32;

/// The score of a row: its vector and its squared length.
pub type Score = Box<dyn Fn(&[f32], f32) -> f32 + Send + Sync>;

/// What one exact search asks of a pass.
pub struct Ask {
    /// The rows a pass of this search reads: the version of the index and the field.
    pub rows: (u64, usize),
    pub score: Score,
    /// The rows the search may find; all without a filter or deletions.
    pub accepted: Option<Vec<u64>>,
    /// How many rows the search keeps.
    pub keep: usize,
}

struct Ticket {
    ask: Ask,
    found: Mutex<Option<Vec<Near>>>,
}

/// The exact searches that wait for a pass, and the pass that runs.
#[derive(Default)]
pub struct Passes {
    waiting: Mutex<Vec<Arc<Ticket>>>,
    running: Mutex<()>,
}

impl std::fmt::Debug for Passes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Passes").finish_non_exhaustive()
    }
}

impl Passes {
    /// What `rows::scan_values` over all the rows gives for the search: the rows it keeps, nearest first
    /// per part of the rows.
    pub fn scan(&self, ask: Ask, rows: &Rows<f32>) -> Vec<Near> {
        // A thread of the pool that blocks would hold up the pass that it waits for.
        if rayon::current_thread_index().is_some() {
            return pass(rows, &[Arc::new(Ticket { ask, found: Mutex::new(None) })]).into_iter().next().unwrap_or_default();
        }
        let own = Arc::new(Ticket { ask, found: Mutex::new(None) });
        lock(&self.waiting).push(own.clone());
        let _running = lock(&self.running);
        if let Some(found) = lock(&own.found).take() {
            return found;
        }
        // The own ticket is still waiting, unless a pass that took it failed.
        let mut batch = vec![own.clone()];
        {
            let mut waiting = lock(&self.waiting);
            waiting.retain(|ticket| !Arc::ptr_eq(ticket, &own));
            batch.extend(waiting.extract_if(.., |ticket| ticket.ask.rows == own.ask.rows).take(MOST - 1));
        }
        let mut found = pass(rows, &batch).into_iter();
        let own_found = found.next().unwrap_or_default();
        batch.iter().skip(1).zip(found).for_each(|(ticket, found)| *lock(&ticket.found) = Some(found));
        own_found
    }
}

/// Scores every row once for all searches of the batch, in parts as `rows::scan_values` does, and gives
/// per search what it keeps of each part, one part after the other.
fn pass(rows: &Rows<f32>, batch: &[Arc<Ticket>]) -> Vec<Vec<Near>> {
    let len = rows.len();
    let parts = load::threads_of(batch.len()).min(len / SCAN).max(1);
    let part = |part: usize| {
        let of = |part: usize| len * part / parts;
        let mut nearest: Vec<Nearest> = batch.iter().map(|ticket| Nearest::new(ticket.ask.keep)).collect();
        let accepts = |ticket: &Arc<Ticket>, row: usize| ticket.ask.accepted.as_deref().is_none_or(|accepted| bit(accepted, row));
        let any = |row: usize| batch.iter().any(|ticket| accepts(ticket, row));
        rows.data.scan(of(part)..of(part + 1), any, |row, vector| {
            let (norm, number) = (rows.norms.get(row).copied().unwrap_or_default(), Row::try_from(row).unwrap_or(Row::MAX));
            for (ticket, nearest) in batch.iter().zip(&mut nearest) {
                if accepts(ticket, row) {
                    nearest.add(Near((ticket.ask.score)(vector, norm), number));
                }
            }
        });
        nearest.into_iter().map(Nearest::into_sorted).collect::<Vec<_>>()
    };
    let parts: Vec<Vec<Vec<Near>>> = if parts == 1 { vec![part(0)] } else { (0..parts).into_par_iter().map(part).collect() };
    let of_search = |search: usize| parts.iter().filter_map(|part| part.get(search)).flatten().copied().collect();
    (0..batch.len()).map(of_search).collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::definition::{IndexKind, parse_stored};
    use crate::engine::Engine;
    use crate::engine::vector::Schema;
    use crate::engine::vector::rows::scan_values;

    fn ask(similarity: f32, accepted: Option<Vec<u64>>, keep: usize) -> Ask {
        let score = Box::new(move |row: &[f32], norm: f32| row.iter().sum::<f32>() * similarity - norm);
        Ask { rows: (0, 0), score, accepted, keep }
    }

    /// One pass for several searches gives each what a scan of its own gives, with the rows it
    /// may find, a vector that scores NaN or -0.0, and fewer rows than it keeps.
    #[test]
    fn a_pass_for_many_searches_scans_as_each_search_alone() {
        let definition = doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": 2, "similarity": "euclidean"}]};
        let schema = Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
        let mut engine = Engine::new("i", &definition).with_vectors(schema);
        let value = |id: i32| match id % 7 {
            0 => vec![f64::NAN, 1.0],
            1 => vec![-0.0, 0.0],
            _ => vec![f64::from(id % 13), f64::from(id % 5) / 4.0],
        };
        let documents: Vec<_> = (0..5000).map(|id| doc! {"_id": id, "v": value(id)}).collect();
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        let rows = &engine.vectors.columns[0].floats;
        let some: Vec<u64> =
            (0..rows.len().div_ceil(64)).map(|word| 0x5555_0000_ffff_0f0f_u64.rotate_left(u32::try_from(word % 64).unwrap())).collect();
        let asks = [ask(1.0, None, 10), ask(-2.0, Some(some.clone()), 3), ask(0.5, None, 9000), ask(1.0, Some(vec![0; some.len()]), 5)];
        let alone: Vec<Vec<Near>> = asks
            .iter()
            .map(|ask| {
                scan_values(&rows.data, 0..rows.len(), ask.accepted.as_deref(), ask.keep, |row, values| {
                    (ask.score)(values, rows.norms.get(row).copied().unwrap())
                })
            })
            .collect();
        let batch: Vec<Arc<Ticket>> = asks.into_iter().map(|ask| Arc::new(Ticket { ask, found: Mutex::new(None) })).collect();
        let sorted = |mut found: Vec<Near>| {
            found.sort_by(|a, b| b.cmp(a));
            found.iter().map(|near| (near.0.to_bits(), near.1)).collect::<Vec<_>>()
        };
        for (alone, together) in alone.into_iter().zip(pass(rows, &batch)) {
            assert_eq!(sorted(together), sorted(alone));
        }
    }
}
