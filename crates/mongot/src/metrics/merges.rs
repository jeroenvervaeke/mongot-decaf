//! The meters of segment merges (`InstrumentedConcurrentMergeScheduler`).

use std::sync::Arc;
use std::time::Instant;

use super::registry::{self, Family, Meter};
use super::{Counter, Distribution, Gauge, Quantiles, Timer, counter, float, gauge, meters, timer};

const SCOPE: [(&str, &str); 1] = [("Scope", "lucene")];

meters! {
    /// What all merges of all indexes record together.
    MERGES: Merges {
        merges: Arc<Counter> = counter("mergeScheduler.numMerges", &SCOPE);
        segments: Arc<Counter> = counter("mergeScheduler.numSegmentsMerged", &SCOPE);
        documents: Arc<Distribution> = registry::meter("mergeScheduler.mergedDocs", "", &SCOPE, Family::Summary, Meter::distribution, || Distribution::summary(Quantiles::Hidden));
        time: Timer = timer("mergeScheduler.mergeTime", "seconds", &SCOPE, Quantiles::Hidden);
        running: Arc<Gauge> = gauge("mergeScheduler.currentlyRunningMerges", &SCOPE);
        merging_documents: Arc<Gauge> = gauge("mergeScheduler.currentlyMergingDocs", &SCOPE);
    }
}

/// A merge that runs; it is measured until it is dropped.
pub struct Running {
    documents: usize,
    started: Instant,
}

impl Running {
    /// A merge of `segments` segments with `documents` documents in all, deleted ones included,
    /// starts.
    pub fn start(segments: usize, documents: usize) -> Self {
        let whole = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
        MERGES.merges.inc();
        MERGES.segments.add(whole(segments));
        MERGES.documents.record(whole(documents));
        MERGES.running.add(1.0);
        MERGES.merging_documents.add(float(documents));
        Self { documents, started: Instant::now() }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        MERGES.time.since(self.started);
        MERGES.running.add(-1.0);
        MERGES.merging_documents.add(-float(self.documents));
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::engine::Engine;

    #[test]
    fn a_merge_is_counted_with_its_segments_and_documents() {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        for segment in 0..9 {
            let documents = [0, 1].map(|n| doc! {"_id": segment * 2 + n, "title": "heat"});
            engine.merge(vec![engine.analyze(&documents)]);
        }
        let (merges, segments, documents) = (MERGES.merges.get(), MERGES.segments.get(), MERGES.documents.sum());
        let merge = engine.next_merge().expect("nine small segments are merged");
        engine.install(merge.run());
        // Other tests may merge at the same time.
        assert!(MERGES.merges.get() > merges);
        assert!(MERGES.segments.get() >= segments + 2);
        assert!(MERGES.documents.sum() >= documents + 4.0);
        assert!(MERGES.time.0.count() > 0);
    }

    #[test]
    fn a_running_merge_shows_until_it_ends() {
        let running = Running::start(3, 1000);
        assert!(MERGES.running.get() >= 1.0 && MERGES.merging_documents.get() >= 1000.0);
        drop(running);
    }
}
