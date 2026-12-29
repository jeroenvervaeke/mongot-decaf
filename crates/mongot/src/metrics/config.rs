//! The indexes of the config state (`ConfigState`, `DefaultConfigManager`), and how they start and
//! go (`IndexLifecycleManager`).

use std::sync::Arc;

use super::{Counter, Gauge, Quantiles, Timer, counter, gauge, meters, timer};

const SCOPE: (&str, &str) = ("Scope", "replication");

meters! {
    CONFIG: Config {
        replication_initialized: Arc<Gauge> = gauge("configManager.replicationInitialized", &[]);
        // Every index has the current format, 6, and feature version 4; none has the oldest one, 5.
        live: [Arc<Gauge>; 3] = of("indexesInCatalog");
        staged: [Arc<Gauge>; 3] = of("stagedIndexes");
    }

    LIFECYCLE: Lifecycle {
        // Opening what is stored of an index generation.
        initialized: Timer = timer("lifecycle.indexInitializationDuration", "seconds", &[], Quantiles::Shown);
        failed_initializations: Arc<Counter> = counter("lifecycle.failedInitializationIndexes", &[]);
        failed_drops: Arc<Counter> = counter("lifecycle.failedDropIndexes", &[]);
        // No index is downloaded from a blob store, and replication starts as soon as an index
        // is open, so these stay at 0 as in Java between those steps.
        _downloads: Arc<Counter> = counter("lifecycle.failedDownloadIndexes", &[]);
        _initialized_now: Arc<Gauge> = gauge("lifecycle.indexesInInitializedState", &[]);
    }
}

/// `live` indexes answer queries and `staged` ones are built to replace them. `initialized` once
/// every live index loaded what was stored.
pub fn set(live: usize, staged: usize, initialized: bool) {
    CONFIG.replication_initialized.set(if initialized { 1.0 } else { 0.0 });
    for (gauges, count) in [(&CONFIG.live, live), (&CONFIG.staged, staged)] {
        let [oldest, current, four] = gauges;
        oldest.set(0.0);
        current.set_count(count);
        four.set_count(count);
    }
}

/// The gauges of `name` by format version 5 and 6, and at feature version 4.
fn of(name: &str) -> [Arc<Gauge>; 3] {
    let format = |version| gauge(&format!("configState.{name}"), &[SCOPE, ("indexFormatVersion", version)]);
    [format("5"), format("6"), gauge(&format!("configState.{name}FeatureVersionFour"), &[SCOPE])]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_indexes_count_by_format_and_feature_version() {
        set(3, 1, true);
        let counts = |gauges: &[Arc<Gauge>; 3]| gauges.each_ref().map(|gauge| gauge.get());
        assert_eq!((counts(&CONFIG.live), counts(&CONFIG.staged)), ([0.0, 3.0, 3.0], [0.0, 1.0, 1.0]));
        assert_eq!(CONFIG.replication_initialized.get(), 1.0);
    }
}
