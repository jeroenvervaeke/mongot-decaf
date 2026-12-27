//! Runs the CPU work of commands on threads of their own. A query can take seconds; on a thread of
//! the runtime it holds up the I/O of every stream, replication among them. A thread per core waits
//! for queries and the one that went idle last takes the next, which costs less than starting a
//! thread or handing over to the runtime's blocking pool. A query that finds every thread busy gets
//! a new one, which ends after a while idle, so it never waits behind a long query and how many
//! run at once is up to the bulkhead alone, as in Java's caching thread pool.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::Thread;
use std::time::{Duration, Instant};

use crate::log::OrCrash;
use crate::panics;

static POOL: LazyLock<Arc<Pool>> = LazyLock::new(|| Pool::start(std::thread::available_parallelism().map_or(1, usize::from)));

/// How long a thread started for a busy moment waits idle for a job before it ends.
const KEEP_EXTRA: Duration = Duration::from_secs(10);

/// Runs `work` on a thread of its own and waits for it without holding a thread of the runtime.
/// A panic in `work` is logged as one of the task that waits, and goes on in that task.
pub async fn run<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let logger = panics::task_logger();
    let done = POOL.run(move || panics::attempt(logger, work)).await;
    done.unwrap_or_else(|text| std::panic::resume_unwind(Box::new(text)))
}

type Job = Box<dyn FnOnce() + Send>;

/// Threads that wait for jobs.
struct Pool {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Jobs for which a thread was woken or started.
    waiting: VecDeque<Job>,
    /// The thread that went idle last is woken first: its core is the likeliest to be awake.
    idle: Vec<Idle>,
}

/// A thread that waits for a job, and whether it was woken for one.
struct Idle {
    thread: Thread,
    woken: Arc<AtomicBool>,
}

impl Pool {
    /// Starts `threads` threads that never end.
    fn start(threads: usize) -> Arc<Self> {
        let pool = Arc::new(Self { state: Mutex::default() });
        for _ in 0..threads {
            pool.spawn(None).or_crash("failed to start the threads of queries");
        }
        pool
    }
    /// `work` must not panic: its thread would end with it.
    async fn run<T: Send + 'static>(self: &Arc<Self>, work: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, result) = tokio::sync::oneshot::channel();
        self.push(Box::new(move || drop(done.send(work()))));
        // A job is dropped without running only when the process ends.
        result.await.unwrap_or_else(|_ended| std::panic::resume_unwind(Box::new(crate::java::NO_MESSAGE)))
    }
    /// Wakes the thread that went idle last for `job`, or starts one when none is idle.
    fn push(self: &Arc<Self>, job: Job) {
        let mut state = self.state();
        state.waiting.push_back(job);
        if let Some(idle) = state.idle.pop() {
            idle.woken.store(true, Ordering::Release);
            idle.thread.unpark();
            return;
        }
        drop(state);
        // Without a new thread the job runs on the next one that is done.
        if let Err(e) = self.spawn(Some(KEEP_EXTRA)) {
            crate::warn!("com.xgen.mongot.server.executors.BulkheadCommandExecutor", "Failed to start a thread for a query", "error" => e.to_string());
        }
    }
    /// Starts a thread that ends after `keep` idle, or never when `None`.
    fn spawn(self: &Arc<Self>, keep: Option<Duration>) -> std::io::Result<()> {
        let pool = self.clone();
        let thread = std::thread::Builder::new().name("query".to_owned()).stack_size(crate::STACK_BYTES);
        thread.spawn(move || pool.serve(keep)).map(drop)
    }
    fn serve(&self, keep: Option<Duration>) {
        let woken = Arc::new(AtomicBool::new(false));
        loop {
            let mut state = self.state();
            if let Some(job) = state.waiting.pop_front() {
                drop(state);
                job();
                continue;
            }
            woken.store(false, Ordering::Relaxed);
            state.idle.push(Idle { thread: std::thread::current(), woken: woken.clone() });
            drop(state);
            if !self.wait(&woken, keep) {
                return;
            }
        }
    }
    /// Waits until the thread is woken, or gives up after `keep`: false when it gave up.
    fn wait(&self, woken: &Arc<AtomicBool>, keep: Option<Duration>) -> bool {
        let until = keep.map(|keep| Instant::now() + keep);
        // `park` may also return without an `unpark`.
        while !woken.load(Ordering::Acquire) {
            let Some(until) = until else {
                std::thread::park();
                continue;
            };
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let mut state = self.state();
                // Woken while the time ran out.
                if woken.load(Ordering::Acquire) {
                    return true;
                }
                state.idle.retain(|idle| !Arc::ptr_eq(&idle.woken, woken));
                return false;
            }
            std::thread::park_timeout(left);
        }
        true
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// The test's runtime has one thread, which must run the other task while the work waits.
    #[tokio::test]
    async fn the_thread_of_the_runtime_runs_other_tasks_while_the_work_runs() {
        let (release, held) = mpsc::channel::<()>();
        let work = run(move || held.recv_timeout(Duration::from_secs(10)).map(|()| 7));
        let other = async move { release.send(()).unwrap() };
        assert_eq!(tokio::join!(work, other).0, Ok(7));
    }

    #[tokio::test]
    async fn a_panic_goes_on_in_the_task_that_waits() {
        let caught = panics::caught("a logger", run(|| panic!("a bug"))).await;
        assert_eq!(caught, Err::<(), _>("a bug".to_owned()));
    }

    #[tokio::test]
    async fn a_job_runs_at_once_while_every_thread_runs_a_long_one() {
        let pool = Pool::start(1);
        // The thread goes idle, so the long job is the one it runs.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (release, held) = mpsc::channel::<()>();
        let long = pool.run(move || held.recv_timeout(Duration::from_secs(10)).is_ok());
        let short = async {
            let short = tokio::time::timeout(Duration::from_secs(5), pool.run(|| 7)).await;
            release.send(()).unwrap();
            short
        };
        assert_eq!(tokio::join!(long, short), (true, Ok(7)));
    }

    #[tokio::test]
    async fn a_thread_started_for_a_busy_moment_ends_after_a_while_idle() {
        let pool = Pool::start(0);
        pool.spawn(Some(Duration::from_millis(200))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(pool.run(|| 7).await, 7);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(pool.state().idle.len(), 1);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(pool.state().idle.len(), 0);
    }

    #[tokio::test]
    async fn every_thread_runs_jobs_after_waiting_idle() {
        let pool = Pool::start(2);
        // Both threads go idle; two jobs that wait for each other need both of them woken.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (release, held) = mpsc::channel::<()>();
        let first = pool.run(move || held.recv_timeout(Duration::from_secs(10)).is_ok());
        let second = pool.run(move || release.send(()).is_ok());
        assert_eq!(tokio::join!(first, second), (true, true));
    }
}
