//! The oplog window of the sync source (`ReplicationOptimeUpdater`): how far behind an index can
//! fall before the changes it needs are gone from the oplog and it has to sync again.

use std::sync::Arc;

use bson::Timestamp;

use super::{Gauge, gauge, meters};

meters! {
    OPLOG: Oplog {
        oldest: Arc<Gauge> = unknown("mongodb.oplog.oldestTimestampSeconds");
        window: Arc<Gauge> = unknown("mongodb.oplog.windowSeconds");
    }
}

/// The oldest entry of the oplog was written at `oldest`, and writes are majority-committed up to
/// `majority`.
pub fn set(oldest: Timestamp, majority: Timestamp) {
    OPLOG.oldest.set(oldest.time.into());
    OPLOG.window.set(majority.time.saturating_sub(oldest.time).into());
}

/// A gauge that shows `NaN` until the oplog was read.
fn unknown(name: &str) -> Arc<Gauge> {
    let gauge = gauge(name, &[]);
    gauge.set(f64::NAN);
    gauge
}
