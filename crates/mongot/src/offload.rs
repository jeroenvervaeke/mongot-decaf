//! Runs the CPU work of a command on a thread outside the runtime. A query can take seconds; on a
//! thread of the runtime it holds up the I/O of every stream, replication among them, and handing
//! that thread's work to another one on every query costs more than the query itself.

use crate::panics;

/// Runs `work` on a thread of its own and waits for it without holding a thread of the runtime.
/// A panic in `work` is logged as one of the task that waits, and goes on in that task.
pub async fn run<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let logger = panics::task_logger();
    let done = tokio::task::spawn_blocking(move || panics::attempt(logger, work)).await;
    match done.map_err(|join| join.try_into_panic()) {
        Ok(Ok(done)) => done,
        Ok(Err(text)) => std::panic::resume_unwind(Box::new(text)),
        Err(Ok(panic)) => std::panic::resume_unwind(panic),
        // The runtime shuts down.
        Err(Err(_cancelled)) => std::panic::resume_unwind(Box::new(crate::java::NO_MESSAGE)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test's runtime has one thread, which must run the other task while the work waits.
    #[tokio::test]
    async fn the_thread_of_the_runtime_runs_other_tasks_while_the_work_runs() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let work = run(move || held.recv_timeout(std::time::Duration::from_secs(10)).map(|()| 7));
        let other = async move { release.send(()).unwrap() };
        assert_eq!(tokio::join!(work, other).0, Ok(7));
    }

    #[tokio::test]
    async fn a_panic_goes_on_in_the_task_that_waits() {
        let caught = panics::caught("a logger", run(|| panic!("a bug"))).await;
        assert_eq!(caught, Err::<(), _>("a bug".to_owned()));
    }
}
