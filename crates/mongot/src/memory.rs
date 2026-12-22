//! The memory monitor: it pauses indexing while the process is close to the memory it can have,
//! so that a growing index stops growing instead of getting the process killed. Queries go on.
//! Java has no such gate: its index is on disk and a lack of memory slows it down.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

static PAUSED: AtomicBool = AtomicBool::new(false);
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
    resident() * (1.0 + share) <= limit() - MERGE_MARGIN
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

/// The cache of pages of vectors read from files, which every index shares: a 16th of the
/// limit, at least 16 MB, and a quarter of what the limit has above 4 GB. Exact searches read
/// every row, so with memory to spare the rows had better all fit.
pub fn page_cache_bytes() -> usize {
    let bytes = (limit() / 16.0 + (limit() - 4096.0 * MEGABYTE).max(0.0) / 4.0).max(16.0 * MEGABYTE);
    // Positive, and far below the largest usize.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::as_conversions, reason = "at least 16 MB")]
    let bytes = bytes as usize;
    bytes
}

/// Waits until indexing may go on. `index_id` is logged once when it has to wait.
pub async fn wait_until_open(index_id: &str) {
    if !paused() {
        return;
    }
    crate::info!(LOGGER, "Indexing is paused until memory is freed", "indexId" => index_id);
    while paused() {
        tokio::time::sleep(PERIOD).await;
    }
}

/// Reads the memory in use every second and sets the gate, until the task is aborted.
pub async fn monitor() {
    loop {
        let (used, limit) = (resident(), limit());
        let was_paused = paused();
        let now_paused = update_gate(&PAUSED, used, limit);
        let short = used + WIDE > pause_mark(limit);
        SHORT.store(short, Ordering::Relaxed);
        crate::engine::load::set_narrow(short);
        let (used, limit) = (format!("{used:.0}"), format!("{limit:.0}"));
        if now_paused && !was_paused {
            crate::warn!(LOGGER, "Memory usage exceeded pause threshold, pausing indexing", "usedBytes" => used, "limitBytes" => limit);
        } else if was_paused && !now_paused {
            crate::info!(LOGGER, "Memory usage fell below resume threshold, resuming indexing", "usedBytes" => used, "limitBytes" => limit);
        }
        tokio::time::sleep(PERIOD).await;
    }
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

    #[test]
    fn the_process_has_resident_memory_and_a_limit() {
        assert!(resident() > 0.0);
        assert!(limit() >= resident());
    }
}
