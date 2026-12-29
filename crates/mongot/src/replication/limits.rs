//! The limits on what replication does at the same time, and who waits for what.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore};

const LOGGER: &str = "com.xgen.mongot.replication.mongodb.MongoDbReplicationManager";
/// How often the waits are reported, and how long one must have lasted.
const REPORT_PERIOD: Duration = Duration::from_secs(60);

static WAITS: Mutex<Waits> = Mutex::new(Waits { next: 0, running: BTreeMap::new() });

/// The waits that go on now by their number, which grows: the first of a kind is its longest.
struct Waits {
    next: u64,
    running: BTreeMap<u64, (String, Instant)>,
}

/// A place in line for something that only so many may do at once. The first to ask is the first
/// to get it, so with any number of indexes each one has its turn.
#[derive(Clone)]
pub struct Slots {
    what: &'static str,
    free: Arc<Semaphore>,
}

impl Slots {
    pub fn new(what: &'static str, count: usize) -> Self {
        Self { what, free: Arc::new(Semaphore::new(count)) }
    }

    /// Waits for a slot, which is free again when the result is dropped.
    pub async fn take(&self) -> Result<OwnedSemaphorePermit, AcquireError> {
        let _wait = Wait::on(self.what);
        self.free.clone().acquire_owned().await
    }
}

/// Something in replication waits, for as long as this lives.
pub struct Wait(u64);

impl Wait {
    pub fn on(what: &str) -> Self {
        let mut waits = waits();
        waits.next += 1;
        let number = waits.next;
        waits.running.insert(number, (what.to_owned(), Instant::now()));
        Self(number)
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        waits().running.remove(&self.0);
    }
}

/// Logs once a minute what replication has been waiting for longer than that, so that an index
/// that makes no progress says why.
pub async fn report() {
    loop {
        tokio::time::sleep(REPORT_PERIOD).await;
        for (what, (count, longest)) in longer_than(REPORT_PERIOD) {
            crate::info!(LOGGER, "Replication is waiting", "for" => what, "waiting" => count, "longestSeconds" => longest.as_secs());
        }
    }
}

/// How many waits of each kind have lasted `limit`, and how long the first of them.
fn longer_than(limit: Duration) -> BTreeMap<String, (usize, Duration)> {
    let mut kinds = BTreeMap::new();
    for (what, since) in waits().running.values().filter(|(_, since)| since.elapsed() >= limit) {
        kinds.entry(what.clone()).or_insert((0, since.elapsed())).0 += 1;
    }
    kinds
}

fn waits() -> MutexGuard<'static, Waits> {
    WAITS.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_wait_is_reported_until_it_ends() {
        const WHAT: &str = "a slot of this test";
        let slots = Slots::new(WHAT, 1);
        let taken = slots.take().await.unwrap();
        let waiting = [slots.clone(), slots.clone()].map(|slots| tokio::spawn(async move { drop(slots.take().await) }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(longer_than(Duration::ZERO).get(WHAT).map(|(count, _)| *count), Some(2));
        assert!(!longer_than(Duration::from_secs(60)).contains_key(WHAT));
        drop(taken);
        for waiting in waiting {
            waiting.await.unwrap();
        }
        assert!(!longer_than(Duration::ZERO).contains_key(WHAT));
    }
}
