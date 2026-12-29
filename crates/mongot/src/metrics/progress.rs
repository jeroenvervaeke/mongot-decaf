//! How far the replication of an index generation or of a materialized view is: its status, its
//! positions, its failures and the type of its `_id`s (`IndexingMetricsUpdater`, and the
//! `IdFieldTypeGauge`s of `ReplicationMetricsUpdater`).

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use bson::{Bson, Timestamp};
use heck::ToShoutySnakeCase;

use super::{Counter, Gauge, Quantiles, Timer, counter, gauge, timer};
use crate::java;
use crate::model::Status;

pub const FEATURE_VERSION: (&str, &str) = ("indexFeatureVersion", "4");
const STATUSES: [Status; 9] = [
    Status::DoesNotExist,
    Status::Failed,
    Status::InitialSync,
    Status::NotStarted,
    Status::RecoveringNonTransient,
    Status::RecoveringTransient,
    Status::Stale,
    Status::Steady,
    Status::Unknown,
];

/// Where the meters of a [`Progress`] are and how they are tagged.
pub struct Shape<'a> {
    /// The start of the names, such as `index.stats`.
    pub stats: &'static str,
    pub generation: &'a str,
    pub index_id: &'a str,
    /// The tag `indexType`.
    pub kind: &'a str,
    /// The tag `indexType` of the `_id` types.
    pub replicated_kind: &'a str,
    /// Whether the statuses are also tagged with the feature version, as those of an index are.
    pub statuses_with_version: bool,
}

pub struct Progress {
    stats: &'static str,
    generation: String,
    index_id: String,
    replicated_kind: String,
    statuses: Vec<(Status, Arc<Gauge>)>,
    /// The `BsonType` of the `_id` of the documents read during an initial sync and in steady
    /// state, at 1 while the replication is in that phase.
    id_types: [(Status, &'static str, OnceLock<Arc<Gauge>>); 2],
    reached: Arc<Gauge>,
    /// The newest position of the sync source.
    possible: Arc<Gauge>,
    lag: Arc<Gauge>,
    /// Applying a batch of changes.
    pub batches: Timer,
    initial_sync_failures: Arc<Counter>,
    steady_state_failures: Arc<Counter>,
    pub stream: StreamMeters,
}

/// What the replication of one index or view records about the change stream it reads
/// (`SteadyStateMetrics`, and the change stream meters of `IndexingMetricsUpdater`).
#[derive(Clone)]
pub struct StreamMeters {
    /// The getMores of its stream in steady state.
    fetched: Timer,
    /// The wait of a getMore in steady state for its turn.
    scheduled: Timer,
    /// Events at least as large as each threshold, which all indexes count together.
    large_events: Vec<(usize, Arc<Counter>)>,
    /// Updates applied as deletes, because their document was gone by lookup time, or had no
    /// `_id`.
    gone: Arc<Counter>,
    without_id: Arc<Counter>,
    /// The resyncs of the initial sync since it last finished.
    pub resyncs: Arc<Gauge>,
}

impl Progress {
    pub fn new(shape: &Shape<'_>) -> Self {
        let own = [("generationId_logString", shape.generation), ("indexId_logString", shape.index_id)];
        let of_type = [&own[..], &[("indexType", shape.kind)]].concat();
        let with_version = [&own[..], &[FEATURE_VERSION]].concat();
        let name = |name: &str| format!("{}.{name}", shape.stats);
        let status_tags = if shape.statuses_with_version { [&of_type[..], &[FEATURE_VERSION]].concat() } else { of_type.clone() };
        let status = |status: Status| {
            let shown = format!("{status:?}").to_shouty_snake_case();
            (status, gauge(&name("indexStatusCode"), &[&status_tags[..], &[("status", &shown)]].concat()))
        };
        gauge(&name("indexFeatureVersion"), &own).set(4.0);
        Self {
            stats: shape.stats,
            generation: shape.generation.to_owned(),
            index_id: shape.index_id.to_owned(),
            replicated_kind: shape.replicated_kind.to_owned(),
            statuses: STATUSES.map(status).into(),
            id_types: [(Status::InitialSync, "initialSync", OnceLock::new()), (Status::Steady, "steadyState", OnceLock::new())],
            reached: gauge(&name("indexing.replicationOpTime"), &own),
            possible: gauge(&name("indexing.maxPossibleReplicationOpTime"), &own),
            lag: gauge(&name("indexing.replicationLagMs"), &of_type),
            batches: timer(&name("indexing.indexingBatchDurations"), "seconds", &[("indexType", shape.kind)], Quantiles::Hidden),
            initial_sync_failures: counter(&name("indexing.initialSyncExceptions"), &with_version),
            steady_state_failures: counter(&name("indexing.steadyStateExceptions"), &with_version),
            stream: StreamMeters::new(shape, &own),
        }
    }

    /// Shows `status` at 1 and the others at 0. The `_id` type of a phase that was left goes to 0.
    pub fn set_status(&self, status: Status) {
        self.statuses.iter().for_each(|(other, gauge)| gauge.set(f64::from(u8::from(*other == status))));
        let left = self.id_types.iter().filter(|(phase, ..)| *phase != status);
        left.filter_map(|(.., gauge)| gauge.get()).for_each(|gauge| gauge.set(0.0));
    }

    /// A document with the `_id` `id` was read while in `status`. The first type that was read in
    /// a phase stays its tag.
    pub fn observe_id(&self, status: Status, id: &Bson) {
        let Some((_, phase, type_of_id)) = self.id_types.iter().find(|(phase, ..)| *phase == status) else {
            return;
        };
        let made = || {
            let tags = [
                ("generationId_logString", &*self.generation),
                ("indexId_logString", &self.index_id),
                ("indexType", &self.replicated_kind),
                ("bsonType", &java::bson_type(id)),
            ];
            gauge(&format!("{}.replication.{phase}.idFieldType", self.stats), &tags)
        };
        type_of_id.get_or_init(made).set(1.0);
    }

    /// The initial sync or the steady state, `during` which it was, failed.
    pub fn failed(&self, during: Status) {
        let failures = if during == Status::InitialSync { &self.initial_sync_failures } else { &self.steady_state_failures };
        failures.inc();
    }

    /// Everything up to `optime` is written.
    pub fn set_reached(&self, optime: Timestamp) {
        self.reached.set(number(optime));
        self.set_possible(optime);
    }

    /// The sync source has writes up to `optime`. The lag counts whole seconds.
    pub fn set_possible(&self, optime: Timestamp) {
        if self.reached.get() == 0.0 {
            return;
        }
        self.possible.set(self.possible.get().max(number(optime)));
        let seconds = |optime: f64| (optime / SECOND).floor();
        self.lag.set((seconds(self.possible.get()) - seconds(self.reached.get())) * 1000.0);
    }

    #[cfg(test)]
    pub fn lag(&self) -> f64 {
        self.lag.get()
    }

    #[cfg(test)]
    pub fn reached(&self) -> f64 {
        self.reached.get()
    }
}

impl StreamMeters {
    fn new(shape: &Shape<'_>, own: &[(&str, &str)]) -> Self {
        let name = |name: &str| format!("{}.{name}", shape.stats);
        let replicated = [own, &[("indexType", shape.replicated_kind)]].concat();
        let to_delete = |reason| {
            counter(&name("indexing.changeStreamUpdateToDelete"), &[own, &[("indexType", shape.kind), ("reason", reason)]].concat())
        };
        let large = |mebibytes: usize| {
            let threshold = format!("{mebibytes}MiB");
            (mebibytes << 20, counter(&name("indexing.largeChangeStreamEvents"), &[("threshold", &threshold)]))
        };
        let steady =
            |timer_name: &str| timer(&name(&format!("replication.steadyState.{timer_name}")), "seconds", &replicated, Quantiles::Hidden);
        Self {
            fetched: steady("perIndexGetMoreDurations"),
            scheduled: steady("schedulingDurations"),
            large_events: [10, 12, 14, 15].map(large).into(),
            gone: to_delete("missing_full_document"),
            without_id: to_delete("missing_document_id"),
            resyncs: gauge(&name("indexing.consecutiveInitialSyncResyncExceptions"), own),
        }
    }

    /// A getMore in steady state that started at `started` has its reply.
    pub fn fetched(&self, started: Instant) {
        self.fetched.since(started);
    }

    /// A getMore in steady state that was asked for at `asked` starts.
    pub fn scheduled(&self, asked: Instant) {
        self.scheduled.since(asked);
    }

    /// The change stream gave an event of `bytes` (`recordDocumentSizeBytes`).
    pub fn event(&self, bytes: usize) {
        self.large_events.iter().filter(|(threshold, _)| bytes >= *threshold).for_each(|(_, counter)| counter.inc());
    }

    /// An update was applied as a delete, for `reason`.
    pub fn to_delete(&self, reason: UpdateToDelete) {
        match reason {
            UpdateToDelete::MissingFullDocument => self.gone.inc(),
            UpdateToDelete::MissingDocumentId => self.without_id.inc(),
        }
    }
}

/// Why an update was applied as a delete (`changeStreamUpdateToDelete`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateToDelete {
    /// The document was gone by lookup time.
    MissingFullDocument,
    /// The looked-up document has no `_id`.
    MissingDocumentId,
}

/// One second in a [`Timestamp`] as a number.
const SECOND: f64 = 4_294_967_296.0;

pub fn number(optime: Timestamp) -> f64 {
    f64::from(optime.time) * SECOND + f64::from(optime.increment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_change_stream_of_an_index_counts_as_java_tags_it() {
        let shape = Shape {
            stats: "index.stats",
            generation: "6b50-f6-u0-a0",
            index_id: "6b50",
            kind: "vector_search_auto_embedding",
            replicated_kind: "vector_search",
            statuses_with_version: true,
        };
        let stream = Progress::new(&shape).stream;
        let before = counter("index.stats.indexing.largeChangeStreamEvents", &[("threshold", "12MiB")]).get();
        stream.event(12 << 20);
        stream.event(1 << 20);
        stream.to_delete(UpdateToDelete::MissingFullDocument);
        stream.to_delete(UpdateToDelete::MissingDocumentId);
        stream.to_delete(UpdateToDelete::MissingDocumentId);
        stream.fetched(Instant::now());
        stream.scheduled(Instant::now());
        assert_eq!(counter("index.stats.indexing.largeChangeStreamEvents", &[("threshold", "12MiB")]).get(), before + 1);
        let text = crate::metrics::render();
        let own = "generationId_logString=\"6b50-f6-u0-a0\",indexId_logString=\"6b50\"";
        for line in [
            format!(
                "mongot_index_stats_indexing_changeStreamUpdateToDelete_total{{{own},indexType=\"vector_search_auto_embedding\",reason=\"missing_full_document\"}} 1.0\n"
            ),
            format!(
                "mongot_index_stats_indexing_changeStreamUpdateToDelete_total{{{own},indexType=\"vector_search_auto_embedding\",reason=\"missing_document_id\"}} 2.0\n"
            ),
            format!("mongot_index_stats_indexing_consecutiveInitialSyncResyncExceptions{{{own}}} 0.0\n"),
            format!(
                "mongot_index_stats_replication_steadyState_perIndexGetMoreDurations_seconds_count{{{own},indexType=\"vector_search\",timeUnit=\"seconds\"}} 1\n"
            ),
            format!(
                "mongot_index_stats_replication_steadyState_schedulingDurations_seconds_count{{{own},indexType=\"vector_search\",timeUnit=\"seconds\"}} 1\n"
            ),
        ] {
            assert!(text.contains(&line), "{line}");
        }
    }
}
