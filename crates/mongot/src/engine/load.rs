//! The threads of the engine: queries share one pool, indexing has another, and the segments of
//! a query that are searched at once a third. In one pool, a query would wait until the work
//! before it is done, and building a graph is long work.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, OnceLock};

use rayon::{ThreadPool, ThreadPoolBuilder};

/// `numIndexingThreads` of the configuration. Without it there is one thread per CPU core.
pub static INDEXING_THREADS: OnceLock<usize> = OnceLock::new();

/// How many threads index documents.
pub fn indexing_threads() -> usize {
    let cores = || std::thread::available_parallelism().map_or(1, usize::from);
    INDEXING_THREADS.get().copied().unwrap_or_else(cores)
}

/// `None` when the system refuses the threads; indexing then shares those of the queries.
static INDEXING: LazyLock<Option<ThreadPool>> = LazyLock::new(|| ThreadPoolBuilder::new().num_threads(indexing_threads()).build().ok());

/// The threads that search the segments of one query at once. They have the stack of the
/// threads that run commands, because a query is run by functions that call themselves.
static SEGMENTS: LazyLock<Option<ThreadPool>> = LazyLock::new(|| ThreadPoolBuilder::new().stack_size(crate::STACK_BYTES).build().ok());

/// Runs `work` on the threads for the segments of one query, or on this thread without them.
pub fn segments<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    match &*SEGMENTS {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

/// One thread, for indexing while memory is short: each thread holds a batch of its own.
static ONE: LazyLock<Option<ThreadPool>> = LazyLock::new(|| ThreadPoolBuilder::new().num_threads(1).build().ok());

static NARROW: AtomicBool = AtomicBool::new(false);

/// How many documents go in one segment when a batch is indexed. One thread makes segments 16
/// times as large: a small segment has every term of its documents again, which takes memory.
pub fn per_segment(documents: usize) -> usize {
    if NARROW.load(Ordering::Relaxed) { documents * 16 } else { documents }
}

/// Makes indexing use one thread while `narrow` holds, and its own threads after.
pub fn set_narrow(narrow: bool) {
    NARROW.store(narrow, Ordering::Relaxed);
}

/// Runs work of indexing, on the threads for that.
pub fn indexing<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    let pool = if NARROW.load(Ordering::Relaxed) { &*ONE } else { &*INDEXING };
    match pool {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

/// Runs work that takes little memory per thread, as building a graph does, on every thread of
/// indexing even while memory is short, and on one while the memory gate is closed: on one thread
/// a graph of 100,000 vectors of 768 floats took most of a sync of 110 s within 1 GB, on eight 37 s.
pub fn building<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    let pool = if CLOSED.load(Ordering::Relaxed) { &*ONE } else { &*INDEXING };
    match pool {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

static CLOSED: AtomicBool = AtomicBool::new(false);

/// Makes [`building`] use one thread while the memory gate is `closed`.
pub fn set_closed(closed: bool) {
    CLOSED.store(closed, Ordering::Relaxed);
}

static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Counts a query as running while it is held.
pub struct Running;

impl Running {
    pub fn start() -> Self {
        RUNNING.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The share of the threads that one of the running queries has.
pub fn threads() -> usize {
    threads_of(1)
}

/// The share of the threads that `queries` of the running queries have together.
pub fn threads_of(queries: usize) -> usize {
    let all = rayon::current_num_threads();
    (all * queries / RUNNING.load(Ordering::Relaxed).max(1)).clamp(1, all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn building_runs_on_every_thread_of_indexing_unless_the_gate_is_closed() {
        assert_eq!(building(rayon::current_num_threads), indexing_threads());
        set_closed(true);
        let closed = building(rayon::current_num_threads);
        set_closed(false);
        assert_eq!(closed, 1);
    }
}
