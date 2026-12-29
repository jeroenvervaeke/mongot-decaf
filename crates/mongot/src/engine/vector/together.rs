//! Exact searches of float vectors that run at the same time read the vectors once, together. A
//! scan of many vectors waits on memory, not on arithmetic, so one pass that scores each vector for
//! several searches while it is in the cache takes about as long as a pass for one.
//!
//! The searches of the same rows go round the rows together, in a sweep of a few stretches. A
//! search that comes while a sweep runs joins it at the next stretch and leaves once it has seen
//! every stretch, so that it neither waits for a whole pass nor makes one of its own. Each search
//! keeps its own query, rows and kernel, so its scores and hits are those that it finds alone.

use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use rayon::prelude::*;

use super::graph::{Near, Nearest, Row};
use super::rows::{Rows, SCAN, bit};
use super::similarity::FloatQuery;
use crate::engine::load;

/// The most searches in a sweep.
const MOST: usize = 32;
/// The searches whose scores of a row are computed at once.
const AT_ONCE: usize = 4;
/// The stretches of the rows that a sweep scans one after the other. A search that comes waits for
/// the stretch that is scanned; each stretch is scanned on all the threads of the sweep.
const STRETCHES: usize = 4;

/// What one exact search asks of a sweep.
pub struct Ask {
    /// The rows a sweep of this search reads: the version of the index and the field.
    pub rows: (u64, usize),
    pub query: FloatQuery,
    /// The rows the search may find; all without a filter or deletions.
    pub accepted: Option<Vec<u64>>,
    /// How many rows the search keeps.
    pub keep: usize,
}

struct Ticket {
    ask: Ask,
    found: Mutex<Option<Vec<Near>>>,
}

/// The exact searches that wait to join a sweep, and the sweep. One thread at a time, of a search
/// of the sweep's rows, scans the sweep's next stretch; a search that has seen every stretch returns
/// at once, also when the next stretch is being scanned.
#[derive(Default)]
pub struct Passes {
    state: Mutex<State>,
    ended: Condvar,
}

#[derive(Default)]
struct State {
    /// In the order they came.
    waiting: Vec<Arc<Ticket>>,
    /// The sweep while no thread scans it.
    sweep: Option<Sweep>,
    running: bool,
}

/// The searches that go round the same rows, and the stretch that is scanned next.
struct Sweep {
    rows: (u64, usize),
    riders: Vec<Rider>,
    next: usize,
}

/// A search in a sweep: the stretch it joined at, and what it found in the stretches since.
struct Rider {
    ticket: Arc<Ticket>,
    joined: usize,
    found: Vec<Near>,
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
        let own = Arc::new(Ticket { ask, found: Mutex::new(None) });
        // A thread of the pool that blocks would hold up the sweep that it waits for.
        if rayon::current_thread_index().is_some() {
            return pass(rows, 0..rows.len(), &[own], 1).into_iter().next().unwrap_or_default();
        }
        let mut state = lock(&self.state);
        state.waiting.push(own.clone());
        loop {
            if let Some(found) = lock(&own.found).take() {
                return found;
            }
            if state.may_lead(&own) {
                state = self.lead(state, rows, &own);
            } else {
                state = self.ended.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    /// Scans stretches of the sweep, or of a new one, until the own search has seen all of them or
    /// the sweep has no searches. Then the sweep waits for the thread of one of its searches.
    fn lead<'a>(&'a self, mut state: MutexGuard<'a, State>, rows: &Rows<f32>, own: &Arc<Ticket>) -> MutexGuard<'a, State> {
        let leading = Leading(self);
        state.running = true;
        let mut sweep = state.sweep.take().unwrap_or(Sweep { rows: own.ask.rows, riders: Vec::new(), next: 0 });
        loop {
            state.join(&mut sweep);
            if sweep.riders.is_empty() || lock(&own.found).is_some() {
                break;
            }
            // The searches that wait meanwhile do not run, so the sweep has their threads too.
            let searches = sweep.riders.len() + state.waiting.len();
            drop(state);
            sweep.scan(rows, searches);
            state = lock(&self.state);
            let ended: Vec<Rider> = sweep.riders.extract_if(.., |rider| rider.joined == sweep.next).collect();
            if !ended.is_empty() {
                ended.into_iter().for_each(|rider| *lock(&rider.ticket.found) = Some(rider.found));
                self.ended.notify_all();
            }
        }
        state.sweep = Some(sweep).filter(|sweep| !sweep.riders.is_empty());
        drop(state);
        drop(leading);
        lock(&self.state)
    }

    /// A sweep that runs until the guard is dropped.
    #[cfg(test)]
    fn hold_sweep(&self) -> Leading<'_> {
        lock(&self.state).running = true;
        Leading(self)
    }

    /// Wakes the searches that wait while the sweep runs on.
    #[cfg(test)]
    fn wake(&self) {
        let _state = lock(&self.state);
        self.ended.notify_all();
    }

    #[cfg(test)]
    fn take_waiting(&self) -> Option<Arc<Ticket>> {
        lock(&self.state).waiting.pop()
    }
}

impl State {
    /// Whether the thread of a search may scan: no other one does, and the sweep, or else the search
    /// that waits longest, has the rows of the search. A search that a failed scan dropped waits again.
    fn may_lead(&mut self, own: &Arc<Ticket>) -> bool {
        if self.running {
            return false;
        }
        let is_own = |ticket: &Arc<Ticket>| Arc::ptr_eq(ticket, own);
        let in_sweep = self.sweep.as_ref().is_some_and(|sweep| sweep.riders.iter().any(|rider| is_own(&rider.ticket)));
        if !in_sweep && !self.waiting.iter().any(is_own) {
            self.waiting.insert(0, own.clone());
        }
        let rows = self.sweep.as_ref().map(|sweep| sweep.rows).or_else(|| self.waiting.first().map(|ticket| ticket.ask.rows));
        rows == Some(own.ask.rows)
    }

    /// Lets the searches of the sweep's rows that wait join the sweep, unless searches of other rows
    /// wait, so that a sweep ends for them.
    fn join(&mut self, sweep: &mut Sweep) {
        if !sweep.riders.is_empty() && self.waiting.iter().any(|ticket| ticket.ask.rows != sweep.rows) {
            return;
        }
        let room = MOST.saturating_sub(sweep.riders.len());
        let joining = self.waiting.extract_if(.., |ticket| ticket.ask.rows == sweep.rows).take(room);
        sweep.riders.extend(joining.map(|ticket| Rider { ticket, joined: sweep.next, found: Vec::new() }).collect::<Vec<_>>());
    }
}

impl Sweep {
    /// Scans the next stretch for every search of the sweep.
    fn scan(&mut self, rows: &Rows<f32>, searches: usize) {
        let of = |stretch: usize| rows.len() * stretch / STRETCHES;
        let tickets: Vec<Arc<Ticket>> = self.riders.iter().map(|rider| rider.ticket.clone()).collect();
        let found = pass(rows, of(self.next)..of(self.next + 1), &tickets, searches);
        self.riders.iter_mut().zip(found).for_each(|(rider, found)| rider.found.extend(found));
        self.next = (self.next + 1) % STRETCHES;
    }
}

/// The thread that scans a sweep, until it is dropped: when the scan fails, the searches that wait
/// wake, and the thread of one of them scans.
struct Leading<'a>(&'a Passes);

impl Drop for Leading<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).running = false;
        self.0.ended.notify_all();
    }
}

/// Scores every row of `range` once for all searches of the batch, in parts as `rows::scan_values`
/// does, and gives per search what it keeps of each part, one part after the other.
/// The pass has the share of the threads of `searches` of the running queries.
fn pass(rows: &Rows<f32>, range: Range<usize>, batch: &[Arc<Ticket>], searches: usize) -> Vec<Vec<Near>> {
    let parts = load::threads_of(searches).min(range.len() / SCAN).max(1);
    let part = |part: usize| {
        let of = |part: usize| range.start + range.len() * part / parts;
        let mut nearest: Vec<Nearest> = batch.iter().map(|ticket| Nearest::new(ticket.ask.keep)).collect();
        let accepts = |ticket: &Arc<Ticket>, row: usize| ticket.ask.accepted.as_deref().is_none_or(|accepted| bit(accepted, row));
        let any = |row: usize| batch.iter().any(|ticket| accepts(ticket, row));
        rows.data.scan(of(part)..of(part + 1), any, |row, vector| {
            let (norm, number) = (rows.norms.get(row).copied().unwrap_or_default(), Row::try_from(row).unwrap_or(Row::MAX));
            for (tickets, nearest) in batch.chunks(AT_ONCE).zip(nearest.chunks_mut(AT_ONCE)) {
                for ((ticket, nearest), score) in tickets.iter().zip(nearest).zip(scores(tickets, vector, norm)) {
                    if accepts(ticket, row) {
                        nearest.add(Near(score, number));
                    }
                }
            }
        });
        nearest.into_iter().map(Nearest::into_sorted).collect::<Vec<_>>()
    };
    let parts: Vec<Vec<Vec<Near>>> = if parts == 1 { vec![part(0)] } else { (0..parts).into_par_iter().map(part).collect() };
    let of_search = |search: usize| parts.iter().filter_map(|part| part.get(search)).flatten().copied().collect();
    (0..batch.len()).map(of_search).collect()
}

/// The scores of a row for up to [`AT_ONCE`] searches, computed at once.
fn scores(tickets: &[Arc<Ticket>], row: &[f32], norm: f32) -> [f32; AT_ONCE] {
    let widen = |scores: &[f32]| std::array::from_fn(|n| scores.get(n).copied().unwrap_or_default());
    match tickets {
        [a, b, c, d] => FloatQuery::scores([&a.ask.query, &b.ask.query, &c.ask.query, &d.ask.query], row, norm),
        [a, b, c] => widen(&FloatQuery::scores([&a.ask.query, &b.ask.query, &c.ask.query], row, norm)),
        [a, b] => widen(&FloatQuery::scores([&a.ask.query, &b.ask.query], row, norm)),
        [a] => widen(&[a.ask.query.score(row, norm)]),
        // A chunk of the batch has from one to `AT_ONCE` tickets.
        _ => [f32::NAN; AT_ONCE],
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::definition::{IndexKind, VectorSimilarity, parse_stored};
    use crate::engine::Engine;
    use crate::engine::vector::Schema;
    use crate::engine::vector::rows::scan_values;

    const DIMENSIONS: usize = 37;

    fn ask(similarity: VectorSimilarity, seed: usize, accepted: Option<Vec<u64>>, keep: usize) -> Ask {
        let query: Vec<f32> = (0..DIMENSIONS).map(|at| f32::from(u16::try_from((seed * 31 + at * 7) % 23).unwrap()) - 11.0).collect();
        Ask { rows: (0, 0), query: FloatQuery::new(similarity, &query), accepted, keep }
    }

    /// A search that has seen every stretch returns at once, also while the sweep runs on: waiting
    /// for the next stretch would leave its thread idle and hold up its client.
    #[test]
    fn a_search_that_has_seen_every_stretch_returns_while_the_sweep_runs_on() {
        let engine = engine(10);
        let (rows, passes) = (&engine.vectors.columns[0].floats, Passes::default());
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let running = passes.hold_sweep();
            scope.spawn(|| sent.send(passes.scan(ask(VectorSimilarity::Euclidean, 0, None, 3), rows)).unwrap());
            let ticket = loop {
                match passes.take_waiting() {
                    Some(ticket) => break ticket,
                    None => std::thread::yield_now(),
                }
            };
            *lock(&ticket.found) = Some(vec![Near(1.0, 7)]);
            passes.wake();
            assert_eq!(received.recv_timeout(std::time::Duration::from_secs(5)), Ok(vec![Near(1.0, 7)]));
            drop(running);
        });
    }

    /// The `keep` nearest that a search found, nearest first, as the caller takes them from the
    /// lists of its parts.
    fn best(mut found: Vec<Near>, keep: usize) -> Vec<(u32, Row)> {
        found.sort_by(|a, b| b.cmp(a));
        found.iter().take(keep).map(|near| (near.0.to_bits(), near.1)).collect()
    }

    fn alone(rows: &Rows<f32>, ask: &Ask) -> Vec<(u32, Row)> {
        let score = |row: usize, values: &[f32]| ask.query.score(values, rows.norms.get(row).copied().unwrap());
        best(scan_values(&rows.data, 0..rows.len(), ask.accepted.as_deref(), ask.keep, score), ask.keep)
    }

    /// A search that comes while a sweep runs joins it at the next stretch, goes round once, and
    /// finds what it finds alone.
    #[test]
    fn a_search_joins_a_running_sweep_at_the_next_stretch_and_goes_round_once() {
        let engine = engine(5000);
        let rows = &engine.vectors.columns[0].floats;
        let ticket = |seed| Arc::new(Ticket { ask: ask(VectorSimilarity::Cosine, seed, None, 10), found: Mutex::new(None) });
        let (first, second) = (ticket(1), ticket(2));
        let mut sweep = Sweep { rows: (0, 0), riders: vec![Rider { ticket: first.clone(), joined: 0, found: Vec::new() }], next: 0 };
        let mut state = State::default();
        sweep.scan(rows, 2);
        state.waiting.push(second.clone());
        state.join(&mut sweep);
        let mut ended = Vec::new();
        for _ in 1..STRETCHES {
            sweep.scan(rows, 2);
            ended.extend(sweep.riders.extract_if(.., |rider| rider.joined == sweep.next));
        }
        let [done] = &ended[..] else { panic!("{} searches ended", ended.len()) };
        assert!(Arc::ptr_eq(&done.ticket, &first));
        assert_eq!(best(done.found.clone(), 10), alone(rows, &first.ask));
        sweep.scan(rows, 2);
        let ended: Vec<Rider> = sweep.riders.extract_if(.., |rider| rider.joined == sweep.next).collect();
        let [done] = &ended[..] else { panic!("{} searches ended", ended.len()) };
        assert!(Arc::ptr_eq(&done.ticket, &second));
        assert_eq!(best(done.found.clone(), 10), alone(rows, &second.ask));
    }

    /// While searches of other rows wait, no search joins a sweep that has searches, so that the
    /// sweep ends and the others get their turn.
    #[test]
    fn searches_of_other_rows_that_wait_stop_a_sweep_from_growing() {
        let ticket = |rows| Arc::new(Ticket { ask: Ask { rows, ..ask(VectorSimilarity::Cosine, 1, None, 10) }, found: Mutex::new(None) });
        let mut sweep = Sweep { rows: (0, 0), riders: vec![Rider { ticket: ticket((0, 0)), joined: 0, found: Vec::new() }], next: 1 };
        let mut state = State { waiting: vec![ticket((1, 0)), ticket((0, 0))], ..State::default() };
        state.join(&mut sweep);
        assert_eq!((sweep.riders.len(), state.waiting.len()), (1, 2));
        sweep.riders.clear();
        state.join(&mut sweep);
        assert_eq!((sweep.riders.len(), state.waiting.len()), (1, 1));
    }

    /// Searches from many threads at once each find what they find alone.
    #[test]
    fn searches_from_many_threads_find_what_each_finds_alone() {
        let engine = engine(5000);
        let (rows, passes) = (&engine.vectors.columns[0].floats, Passes::default());
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let passes = &passes;
                scope.spawn(move || {
                    for seed in (0..12).map(|search| thread * 12 + search) {
                        let found = passes.scan(ask(VectorSimilarity::DotProduct, seed, None, 10), rows);
                        assert_eq!(best(found, 10), alone(rows, &ask(VectorSimilarity::DotProduct, seed, None, 10)));
                    }
                });
            }
        });
    }

    fn engine(documents: i32) -> Engine {
        let definition = doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": 37, "similarity": "euclidean"}]};
        let schema = Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
        let mut engine = Engine::new("i", &definition).with_vectors(schema);
        let value = |id: i32, at: i32| match (id % 7, at) {
            (0, 0) => f64::NAN,
            (1, _) => -0.0,
            _ => f64::from((id * 13 + at * 5) % 17) / 4.0 - 2.0,
        };
        let documents: Vec<_> =
            (0..documents).map(|id| doc! {"_id": id, "v": (0..37).map(|at| value(id, at)).collect::<Vec<_>>()}).collect();
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        engine
    }

    /// One pass for several searches gives each what a scan of its own gives, with the rows it
    /// may find, a vector that scores NaN or -0.0, fewer rows than it keeps, and searches whose
    /// scores are computed at once, also with other similarities among them.
    #[test]
    fn a_pass_for_many_searches_scans_as_each_search_alone() {
        use VectorSimilarity::{Cosine, DotProduct, Euclidean};
        let engine = engine(5000);
        let rows = &engine.vectors.columns[0].floats;
        let some: Vec<u64> =
            (0..rows.len().div_ceil(64)).map(|word| 0x5555_0000_ffff_0f0f_u64.rotate_left(u32::try_from(word % 64).unwrap())).collect();
        let none = vec![0; some.len()];
        let asks = [
            ask(Cosine, 1, None, 10),
            ask(Cosine, 2, Some(some.clone()), 3),
            ask(Cosine, 3, None, 9000),
            ask(Cosine, 4, Some(none), 5),
            ask(DotProduct, 5, None, 10),
            ask(Euclidean, 6, Some(some), 10),
            ask(DotProduct, 7, None, 10),
            ask(Euclidean, 8, None, 7),
            ask(Euclidean, 9, None, 4),
        ];
        let alone: Vec<_> = asks.iter().map(|ask| alone(rows, ask)).collect();
        let batch: Vec<Arc<Ticket>> = asks.into_iter().map(|ask| Arc::new(Ticket { ask, found: Mutex::new(None) })).collect();
        for ((alone, together), ticket) in alone.into_iter().zip(pass(rows, 0..rows.len(), &batch, batch.len())).zip(&batch) {
            assert_eq!(best(together, ticket.ask.keep), alone);
        }
    }
}
