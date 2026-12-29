//! The meters of synonym syncs (`SynonymSyncMetrics`, `SynonymManager`).

use std::sync::Arc;

use super::{Counter, Gauge, Quantiles, Timer, counter, gauge, meters, timer};

meters! {
    /// What all synonym syncs record together.
    SYNONYMS: Synonyms {
        syncs: Timer = timer("synonymSync.syncDurations", "seconds", &[], Quantiles::Shown);
        scans: Arc<Counter> = counter("synonymSync.collScans", &[]);
        rescans: Arc<Counter> = counter("synonymSync.collScansTriggeredByChangeStream", &[]);
        scan_times: Timer = timer("synonymSync.collScanDurations", "seconds", &[], Quantiles::Shown);
        failures: Arc<Counter> = counter("synonymSync.exceptions", &[]);
        waiting: Arc<Gauge> = gauge("synonymSync.queueDepth", &[]);
        opened_scans: Timer = timer("indexing.synonymSyncCollectionScan.openScanDurations", "seconds", &[], Quantiles::Shown);
        scan_batches: Timer = timer("indexing.synonymSyncCollectionScan.getMoreDurations", "seconds", &[], Quantiles::Shown);
        event_batches: Timer = timer("indexing.synonymSyncChangeStream.getMoreDurations", "seconds", &[], Quantiles::Shown);
    }
}
