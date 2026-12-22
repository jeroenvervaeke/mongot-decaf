//! Admission control for queries (`BulkheadCommandExecutor`): a fixed number run at once, a
//! fixed number wait, and the rest are rejected so the caller can retry on another node.

use std::time::Instant;

use tokio::sync::Semaphore;

use crate::metrics::server::SERVER;

/// Why a query did not run.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Rejection {
    /// `LoadSheddingRejectedException`.
    #[error("Query rejected: search server is currently at capacity. Please try again later.")]
    AtCapacity,
    /// `CancelledStreamSkipException`.
    #[error("skipped: stream was cancelled before execution")]
    StreamCancelled,
}

#[derive(Debug)]
pub struct Bulkhead {
    workers: Semaphore,
    /// One slot per query that runs or waits.
    slots: Semaphore,
}

impl Bulkhead {
    /// `RegularBlockingRequestSettings`: each bound is its multiplier times the CPU count,
    /// rounded up and at least 1. A multiplier of zero bounds nothing.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        clippy::as_conversions,
        reason = "a positive multiplier times a CPU count"
    )]
    pub fn new(workers: f64, queue: f64, cpus: usize) -> Self {
        let bound = |multiplier: f64| (multiplier > 0.0).then(|| ((multiplier * cpus as f64).ceil() as usize).max(1));
        let slots = bound(workers).zip(bound(queue)).map(|(workers, queue)| workers + queue);
        let semaphore = |bound: Option<usize>| {
            let bound = bound.unwrap_or(Semaphore::MAX_PERMITS);
            (bound, Semaphore::new(bound))
        };
        let (workers, slots) = (semaphore(bound(workers)), semaphore(slots));
        SERVER.set_pool_size(workers.0, slots.0.saturating_sub(workers.0));
        Self { workers: workers.1, slots: slots.1 }
    }

    /// Runs `query` on a free worker, or after waiting in the queue for one. A query whose
    /// stream was cancelled while it waited is skipped.
    pub async fn run<T>(&self, cancelled: impl Fn() -> bool, query: impl Future<Output = T>) -> Result<T, Rejection> {
        let slot = self.slots.try_acquire().map_err(|_full| {
            SERVER.rejected.inc();
            Rejection::AtCapacity
        })?;
        let arrived = Instant::now();
        let waiting = (SERVER.waiting.hold(), SERVER.room.hold_one_less());
        let worker = self.workers.acquire().await.map_err(|_closed| Rejection::AtCapacity)?;
        drop(waiting);
        SERVER.waited.since(arrived);
        let (started, _running) = (Instant::now(), SERVER.running.hold());
        let outcome = if cancelled() {
            SERVER.cancelled.inc();
            Err(Rejection::StreamCancelled)
        } else {
            Ok(query.await)
        };
        drop((worker, slot));
        SERVER.ran.since(started);
        SERVER.completed.inc();
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::oneshot;

    use super::*;

    #[tokio::test]
    async fn one_runs_one_waits_and_the_third_is_rejected() {
        let bulkhead = Arc::new(Bulkhead::new(0.0001, 0.0001, 8));
        let (release, held) = oneshot::channel::<()>();
        let first = tokio::spawn({
            let bulkhead = bulkhead.clone();
            async move { bulkhead.run(|| false, async { held.await.ok() }).await }
        });
        while bulkhead.workers.available_permits() == 1 {
            tokio::task::yield_now().await;
        }
        let second = tokio::spawn({
            let bulkhead = bulkhead.clone();
            async move { bulkhead.run(|| true, async {}).await }
        });
        while bulkhead.slots.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(bulkhead.run(|| false, async {}).await, Err(Rejection::AtCapacity));
        release.send(()).unwrap();
        assert!(first.await.unwrap().is_ok());
        assert_eq!(second.await.unwrap(), Err(Rejection::StreamCancelled));
        assert_eq!(bulkhead.slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn nothing_is_rejected_without_a_bound_on_the_queue() {
        let bulkhead = Bulkhead::new(0.5, 0.0, 8);
        let _held = bulkhead.workers.acquire_many(3).await;
        assert_eq!(bulkhead.run(|| false, async { 1 }).await, Ok(1));
        assert!(bulkhead.slots.available_permits() > 1_000_000);
    }
}
