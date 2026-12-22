//! The disk monitor: it pauses replication when the data volume fills up and crashes the
//! process before the volume is full.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::config::DiskMonitor;

const LOGGER: &str = "com.xgen.mongot.monitor.PeriodicDiskMonitor";
/// `DEFAULT_DISK_UTILIZATION_UPDATE_PERIOD`.
const PERIOD: Duration = Duration::from_secs(5);

static REPLICATION_PAUSED: AtomicBool = AtomicBool::new(false);
static INITIAL_SYNC_PAUSED: AtomicBool = AtomicBool::new(false);

/// True while the data volume is too full to replicate. Replication checks it before it starts
/// or resumes an index.
pub fn replication_paused() -> bool {
    REPLICATION_PAUSED.load(Ordering::Relaxed)
}

/// True while the data volume is too full to start an initial sync.
pub fn initial_sync_paused() -> bool {
    INITIAL_SYNC_PAUSED.load(Ordering::Relaxed)
}

/// Sets a gate from the utilization: it closes above `close_above` and opens again below
/// `open_below`. Returns whether it is open.
fn update_gate(paused: &AtomicBool, utilization: f64, open_below: f64, close_above: f64) -> bool {
    let was_paused = paused.load(Ordering::Relaxed);
    let now_paused = if was_paused { utilization >= open_below } else { utilization > close_above };
    paused.store(now_paused, Ordering::Relaxed);
    !now_paused
}

/// Reads the utilization once and sets the gates, then repeats that every five seconds until
/// the task is aborted.
pub async fn monitor(data_path: PathBuf, config: DiskMonitor) {
    crate::metrics::gauge("system.disk.monitor", &[]).set(1.0);
    crate::info!(LOGGER, "Beginning periodic disk monitoring", "interval" => "PT5S");
    let mut any_gate_was_opened = false;
    for first in std::iter::once(true).chain(std::iter::repeat(false)) {
        let utilization = match utilization(&data_path) {
            Ok(utilization) => utilization,
            Err(e) => crate::log::crash("failed to update disk metrics", e),
        };
        let replication =
            update_gate(&REPLICATION_PAUSED, utilization, config.resume_replication_threshold.0, config.pause_replication_threshold.0);
        let initial_sync =
            update_gate(&INITIAL_SYNC_PAUSED, utilization, config.resume_initial_sync_threshold.0, config.pause_initial_sync_threshold.0);
        if first && !replication {
            crate::warn!(
                "com.xgen.mongot.config.provider.CommonUtils",
                "Disk usage exceeded pause threshold, pausing replication on initialization."
            );
        }
        if !first && any_gate_was_opened && utilization >= config.crash_threshold.0 {
            // The missing space is the reference's.
            let reason = "disk utilization has reached critical threshold, crashing to abortpending merges and writes";
            crate::log::crash(reason, format!("disk utilization {utilization}"));
        }
        any_gate_was_opened |= replication || initial_sync;
        tokio::time::sleep(PERIOD).await;
    }
}

/// The used fraction of the volume that holds `path`, counting space reserved for root as used.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "block counts are far below 2^53")]
fn utilization(path: &std::path::Path) -> Result<f64, rustix::io::Errno> {
    let volume = rustix::fs::statvfs(path)?;
    Ok((volume.f_blocks - volume.f_bavail) as f64 / volume.f_blocks as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gate_closes_above_its_threshold_and_opens_below_the_lower_one() {
        let paused = AtomicBool::new(false);
        let seen = [0.7, 0.81, 0.6, 0.49, 0.8].map(|u| update_gate(&paused, u, 0.5, 0.8));
        assert_eq!(seen, [true, false, false, true, true]);
    }
}
