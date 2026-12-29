//! The memory monitor: it pauses indexing while the process is close to the memory it can have,
//! so that a growing index stops growing instead of getting the process killed. Queries go on.
//! Java has no such gate: its index is on disk and a lack of memory slows it down. The monitor
//! also sizes the shared cache of pages of vectors to the memory that is left.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::time::Instant;

use crate::engine::pages;

const MEGABYTE: f64 = 1024.0 * 1024.0;
const LOGGER: &str = "com.xgen.mongot.monitor.PeriodicMemoryMonitor";
/// Memory grows faster than a disk fills up, so it is read more often.
const PERIOD: Duration = Duration::from_secs(1);
/// The share of the limit above which indexing pauses. The rest is for merges, queries and the
/// batch that is being indexed.
const PAUSE_ABOVE: f64 = 0.85;
/// The bytes that are always left below the limit. Above the resume mark one thread indexes one
/// batch at a time: a batch of 16 MB is about 85 MB of documents, and its segments as much again.
const HEADROOM: f64 = 256.0 * MEGABYTE;
/// What indexing on every thread with the next batch fetched meanwhile takes more than indexing
/// on one thread: about 500 MB at the start of a scan, measured with 8 threads.
const WIDE: f64 = 512.0 * MEGABYTE;
/// The bytes a merge leaves below the limit, for queries and the batch that is being indexed.
const MERGE_MARGIN: f64 = 128.0 * MEGABYTE;
/// How far below the pause mark indexing goes on again, as a share of the limit.
const RESUME_GAP: f64 = 0.1;
/// How long indexing waits at a closed gate while memory does not fall before it indexes one
/// batch anyway. Memory the index itself holds is not freed by waiting, and an index that never
/// grows again never finishes its initial sync; a commit while paused offloads what it can first.
const STUCK: Duration = Duration::from_secs(15);
/// The share of the limit by which memory has to fall while indexing waits to count as falling.
const FALLING: f64 = 0.01;
/// The share of the limit by which memory may grow, after a closed gate let a batch through, before
/// indexing waits again: memory in use moves by some megabytes from one second to the next.
const GROWING: f64 = 0.05;
/// The share of the limit that the cache of pages may take at most, when that memory is free.
const CACHE_SHARE: f64 = 0.6;
/// The smallest cache of pages, for the pages one search reads at once.
const CACHE_MIN: f64 = 16.0 * MEGABYTE;
/// The bytes the cache of pages leaves below the resume mark, so that it does not close the gate.
const CACHE_MARGIN: f64 = 32.0 * MEGABYTE;

static PAUSED: AtomicBool = AtomicBool::new(false);
/// The memory in use, as bits of an f64, when a closed gate last let a batch through because
/// memory did not fall; NaN when the gate opened since.
static RELEASED: AtomicU64 = AtomicU64::new(NONE);
const NONE: u64 = 0x7ff8_0000_0000_0000;
static SHORT: AtomicBool = AtomicBool::new(false);

/// True while the process uses too much memory to index more.
pub fn paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

/// Whether a merge that rewrites `share` of the documents of an index fits below the limit. The
/// index takes at most what the process has, so the merge needs at most that share of it for a
/// moment. A merge also runs while indexing pauses: its result takes less than its sources, about
/// a quarter for segments of a batch, so merges are what frees memory.
pub fn has_room(share: f64) -> bool {
    // The cache of pages gives its memory up within a second, so it does not count.
    let cached = pages::weight();
    (resident() - cached).max(0.0) * (1.0 + share) <= limit() - MERGE_MARGIN
}

/// True while indexing on every thread could take the process above the pause mark: indexing then
/// takes one thread and one batch at a time, in larger segments, which keeps less memory in flight.
pub fn is_short() -> bool {
    SHORT.load(Ordering::Relaxed)
}

/// The cache of the store of one index: a 32nd of the limit, from 16 to 128 MB.
pub fn store_cache_bytes() -> usize {
    let bytes = (limit() / 32.0).clamp(16.0 * MEGABYTE, 128.0 * MEGABYTE);
    // In range by the clamp.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::as_conversions, reason = "clamped above")]
    let bytes = bytes as usize;
    bytes
}

/// Waits until indexing may go on. `index_id` is logged once when it has to wait.
pub async fn wait_until_open(index_id: &str) {
    if !paused() {
        return;
    }
    let (used, limit) = (resident(), limit());
    if is_steady(&RELEASED, used, limit) {
        return;
    }
    crate::info!(LOGGER, "Indexing is paused until memory is freed", "indexId" => index_id);
    if wait_while(paused, resident, limit, &RELEASED).await == Opened::Stuck {
        crate::warn!(LOGGER, "Memory is not freed while indexing is paused, indexing one batch", "indexId" => index_id);
    }
}

/// Reads the memory in use every second, sets the gate and sizes the cache of pages, until the
/// task is aborted.
pub async fn monitor() {
    loop {
        let (used, limit) = (resident(), limit());
        pages::set_capacity(cache_bytes(used, pages::weight(), limit));
        let was_paused = paused();
        let now_paused = update_gate(&PAUSED, used, limit);
        let short = used + WIDE > pause_mark(limit);
        SHORT.store(short, Ordering::Relaxed);
        crate::engine::load::set_narrow(short);
        crate::engine::load::set_closed(now_paused);
        let (used, limit) = (format!("{used:.0}"), format!("{limit:.0}"));
        if now_paused && !was_paused {
            crate::warn!(LOGGER, "Memory usage exceeded pause threshold, pausing indexing", "usedBytes" => used, "limitBytes" => limit);
        } else if was_paused && !now_paused {
            crate::info!(LOGGER, "Memory usage fell below resume threshold, resuming indexing", "usedBytes" => used, "limitBytes" => limit);
        }
        tokio::time::sleep(PERIOD).await;
    }
}

/// Why a wait at the gate ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opened {
    /// Memory fell below the resume mark.
    Freed,
    /// Memory did not fall for [`STUCK`].
    Stuck,
    /// Memory fell back to where it was when the gate last let a batch through ([`is_steady`]).
    Settled,
}

/// Waits while `paused`, until `used` is steady again, and at most [`STUCK`] after it last fell by
/// a [`FALLING`] share of `limit`.
async fn wait_while(paused: impl Fn() -> bool, used: impl Fn() -> f64, limit: f64, released: &AtomicU64) -> Opened {
    let (mut lowest, mut since) = (used(), Instant::now());
    while paused() {
        if since.elapsed() >= STUCK {
            released.store(used().to_bits(), Ordering::Relaxed);
            return Opened::Stuck;
        }
        tokio::time::sleep(PERIOD).await;
        let now = used();
        if is_steady(released, now, limit) {
            return Opened::Settled;
        }
        if now < lowest - FALLING * limit {
            (lowest, since) = (now, Instant::now());
        }
    }
    released.store(NONE, Ordering::Relaxed);
    Opened::Freed
}

/// Whether memory stayed near where it was when a closed gate last let a batch through, within a
/// [`GROWING`] share of `limit`, and leaves a merge its margin: indexing then goes on one batch
/// after the other without a wait, since waiting would not free memory. Memory that grows past
/// that waits [`STUCK`] again, and the level it then has counts.
fn is_steady(released: &AtomicU64, used: f64, limit: f64) -> bool {
    let level = f64::from_bits(released.load(Ordering::Relaxed));
    used <= level + GROWING * limit && used <= limit - MERGE_MARGIN
}

/// The bytes the cache of pages may hold: what is left below the resume mark beside the memory
/// in use without the `cached` bytes, within its smallest size and its share of the limit.
fn cache_bytes(used: f64, cached: f64, limit: f64) -> u64 {
    let free = resume_mark(limit) - (used - cached).max(0.0) - CACHE_MARGIN;
    let bytes = free.min(CACHE_SHARE * limit).max(CACHE_MIN);
    // Positive by the floor, and far below the largest u64.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::as_conversions, reason = "at least CACHE_MIN")]
    let bytes = bytes as u64;
    bytes
}

/// The bytes in use above which indexing pauses.
fn pause_mark(limit: f64) -> f64 {
    (PAUSE_ABOVE * limit).min(limit - HEADROOM)
}

/// The bytes in use below which indexing goes on again.
fn resume_mark(limit: f64) -> f64 {
    pause_mark(limit) - RESUME_GAP * limit
}

/// Sets the gate from the bytes in use and the limit. Returns whether it is closed.
fn update_gate(paused: &AtomicBool, used: f64, limit: f64) -> bool {
    let now_paused = if paused.load(Ordering::Relaxed) { used >= resume_mark(limit) } else { used > pause_mark(limit) };
    paused.store(now_paused, Ordering::Relaxed);
    now_paused
}

/// The bytes of memory the process may have.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a limit needs no exact count")]
fn limit() -> f64 {
    crate::metrics::memory_total() as f64
}

/// The anonymous memory of the process in bytes: what the system cannot take back without
/// ending it. Files it caches are left out.
fn resident() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kilobytes = status.lines().find_map(|line| line.strip_prefix("RssAnon:")?.split_whitespace().next()?.parse::<f64>().ok());
    kilobytes.unwrap_or(0.0) * 1024.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gate_closes_above_its_share_of_a_large_limit_and_opens_below_the_lower_mark() {
        let (paused, gigabyte) = (AtomicBool::new(false), 1024.0 * 1024.0 * 1024.0);
        let seen = [70.0, 86.0, 80.0, 74.0, 85.0].map(|used| update_gate(&paused, used * gigabyte, 100.0 * gigabyte));
        assert_eq!(seen, [false, true, true, false, false]);
    }

    #[test]
    fn a_small_limit_keeps_the_headroom_free() {
        let (paused, megabyte) = (AtomicBool::new(false), 1024.0 * 1024.0);
        let seen = [700.0, 780.0, 680.0, 650.0].map(|used| update_gate(&paused, used * megabyte, 1024.0 * megabyte));
        assert_eq!(seen, [false, true, true, false]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_gate_lets_indexing_go_on_when_memory_does_not_fall() {
        let released = AtomicU64::new(NONE);
        let opened = tokio::time::timeout(STUCK * 4, wait_while(|| true, || 300.0 * MEGABYTE, 512.0 * MEGABYTE, &released)).await;
        assert_eq!(opened, Ok(Opened::Stuck));
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_gate_waits_while_memory_falls() {
        let started = Instant::now();
        let used = move || 500.0 * MEGABYTE - started.elapsed().as_secs_f64() * 10.0 * MEGABYTE;
        let opened = tokio::time::timeout(STUCK * 2, wait_while(|| true, used, 512.0 * MEGABYTE, &AtomicU64::new(NONE))).await;
        assert!(opened.is_err(), "{opened:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_gate_does_not_wait() {
        assert_eq!(wait_while(|| false, || 0.0, 512.0 * MEGABYTE, &AtomicU64::new(NONE)).await, Opened::Freed);
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_batch_let_through_steady_memory_goes_on_and_growing_memory_waits() {
        let (released, limit) = (AtomicU64::new(NONE), 512.0 * MEGABYTE);
        assert!(!is_steady(&released, 300.0 * MEGABYTE, limit), "nothing was let through yet");
        wait_while(|| true, || 300.0 * MEGABYTE, limit, &released).await;
        assert!(is_steady(&released, 325.0 * MEGABYTE, limit));
        assert!(!is_steady(&released, 327.0 * MEGABYTE, limit), "grew by more than 5 % of the limit");
        wait_while(|| false, || 0.0, limit, &released).await;
        assert!(!is_steady(&released, 300.0 * MEGABYTE, limit), "the gate opened since");
    }

    /// What a batch takes for a while, and gives back, does not make the next batch wait long.
    #[tokio::test(start_paused = true)]
    async fn after_a_batch_let_through_memory_that_falls_back_goes_on() {
        let (released, limit) = (AtomicU64::new(NONE), 512.0 * MEGABYTE);
        wait_while(|| true, || 300.0 * MEGABYTE, limit, &released).await;
        let started = Instant::now();
        let used = move || 380.0 * MEGABYTE - started.elapsed().as_secs_f64() * 10.0 * MEGABYTE;
        assert_eq!(wait_while(|| true, used, limit, &released).await, Opened::Settled);
        assert!(started.elapsed() < STUCK, "{:?}", started.elapsed());
    }

    #[test]
    fn steady_memory_leaves_a_merge_its_margin() {
        let (released, limit) = (AtomicU64::new((500.0 * MEGABYTE).to_bits()), 512.0 * MEGABYTE);
        assert!(!is_steady(&released, 500.0 * MEGABYTE, limit));
    }

    #[rstest::rstest]
    #[case::the_rows_fit_beside_the_index(1024.0, 260.0, 0.0, 373.6)]
    #[case::the_cache_counts_as_free(1024.0, 560.0, 300.0, 373.6)]
    #[case::a_small_limit_keeps_the_smallest_cache(512.0, 250.0, 0.0, 16.0)]
    #[case::a_large_limit_caps_the_share(10240.0, 300.0, 0.0, 6144.0)]
    fn the_cache_of_pages_takes_what_is_left_below_the_resume_mark(
        #[case] limit: f64,
        #[case] used: f64,
        #[case] cached: f64,
        #[case] expected: f64,
    ) {
        let bytes = cache_bytes(used * MEGABYTE, cached * MEGABYTE, limit * MEGABYTE);
        assert!((bytes as f64 / MEGABYTE - expected).abs() < 1.0, "{} MB", bytes as f64 / MEGABYTE);
    }

    #[test]
    fn the_process_has_resident_memory_and_a_limit() {
        assert!(resident() > 0.0);
        assert!(limit() >= resident());
    }
}
