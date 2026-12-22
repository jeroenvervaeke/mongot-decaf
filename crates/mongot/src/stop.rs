//! Stops the work of a query once nobody waits for it any more: its stream was cancelled, or its
//! deadline passed. The work checks [`requested`] in its loops and returns early with what it has;
//! [`within`] then discards that and gives the reason instead.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    /// What the work on this thread stops for.
    static CURRENT: RefCell<Option<Stop>> = const { RefCell::new(None) };
}

/// When one query stops.
#[derive(Clone, Debug, Default)]
pub struct Stop {
    cancelled: Option<Arc<AtomicBool>>,
    /// Milliseconds since the epoch, as `deadlineTimestampMs` says.
    deadline: Option<i64>,
}

/// Why a query stopped before it was done.
#[derive(Debug, PartialEq, Eq)]
pub enum Reason {
    Cancelled,
    Expired,
}

impl Stop {
    /// Stops when `cancelled` is set or, if there is one, at the `deadline`.
    pub fn new(cancelled: Arc<AtomicBool>, deadline: Option<i64>) -> Self {
        Self { cancelled: Some(cancelled), deadline }
    }

    fn reason(&self) -> Option<Reason> {
        if self.cancelled.as_ref().is_some_and(|cancelled| cancelled.load(Ordering::Relaxed)) {
            return Some(Reason::Cancelled);
        }
        let now = || bson::DateTime::now().timestamp_millis();
        self.deadline.is_some_and(|deadline| deadline <= now()).then_some(Reason::Expired)
    }
}

/// Runs `work` on this thread, which stops early for `stop`. Its result, or why it stopped.
pub fn within<T>(stop: Stop, work: impl FnOnce() -> T) -> Result<T, Reason> {
    let reason = stop.clone();
    let done = carried(Some(stop), work);
    reason.reason().map_or(Ok(done), Err)
}

/// What the work on this thread stops for, to carry it to the threads that help with it.
pub fn current() -> Option<Stop> {
    CURRENT.with_borrow(Clone::clone)
}

/// Runs `work` on this thread with what another thread's work stops for, from [`current`].
pub fn carried<T>(stop: Option<Stop>, work: impl FnOnce() -> T) -> T {
    let _scope = Scope(CURRENT.replace(stop));
    work()
}

/// Whether the work that runs on this thread should stop.
pub fn requested() -> bool {
    CURRENT.with_borrow(|current| current.as_ref().is_some_and(|stop| stop.reason().is_some()))
}

/// Puts back what the thread stopped for before, also when the work panics.
struct Scope(Option<Stop>);

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.set(self.0.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_that_is_cancelled_stops_and_gives_the_reason() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Stop::new(cancelled.clone(), None);
        let steps = within(stop.clone(), || (0..10).take_while(|step| *step < 3 || !requested()).count());
        assert_eq!(steps, Ok(10));
        let steps = within(stop, || {
            (0..10)
                .take_while(|step| {
                    if *step == 3 {
                        cancelled.store(true, Ordering::Relaxed);
                    }
                    !requested()
                })
                .count()
        });
        assert_eq!(steps, Err(Reason::Cancelled));
        assert!(!requested(), "outside of the work nothing stops");
    }

    #[test]
    fn a_deadline_that_passed_stops_the_work() {
        let stop = Stop::new(Arc::default(), Some(1));
        assert_eq!(within(stop, requested), Err(Reason::Expired));
        let later = bson::DateTime::now().timestamp_millis() + 60_000;
        assert_eq!(within(Stop::new(Arc::default(), Some(later)), requested), Ok(false));
    }

    #[test]
    fn work_in_work_stops_for_its_own_reason_and_the_outer_one_goes_on() {
        let inner = Stop::new(Arc::new(AtomicBool::new(true)), None);
        let outer = within(Stop::default(), || (within(inner, || ()), requested()));
        assert_eq!(outer, Ok((Err(Reason::Cancelled), false)));
    }
}
