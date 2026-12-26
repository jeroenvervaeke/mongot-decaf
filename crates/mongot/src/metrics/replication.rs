//! The meters of initial syncs and change streams (`InitialSyncQueue`, `BufferlessInitialSyncManager`,
//! `SyncChangeStreamDispatcher` and `ReplicationMetricsUpdater`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::progress::StreamMeters;
use super::{
    Counter, Distribution, Gauge, Held, Quantiles, Timer, before_reading, count, counter, gauge, gauge_in, histogram, histogram_of_seconds,
    meters, summary, timer, timer_without_unit,
};
use crate::replication::mongod::{Failure, STREAM_EVENT};

const GET_MORE_SECONDS: &[f64] = &[0.01, 0.05, 0.1, 0.25, 0.5, 0.7, 0.8, 0.9, 0.95, 1.0, 1.1, 1.5, 2.0, 3.0, 5.0, 10.0];
const BYTES_PER_SECOND: &[f64] = &[1e6, 3e6, 1e7, 3e7, 1e8, 209_715_200.0, 314_572_800.0];
const MEGABYTE: u64 = 1 << 20;
/// The sizes of a collection by which the speed of initial syncs is shown, each up to a limit in MB.
const SIZES: [(u64, &str); 4] = [(100, "lt_100MB"), (1024, "100MB_1GB"), (5 * 1024, "1GB_5GB"), (10 * 1024, "5GB_10GB")];
/// A change stream batch of this size hit the limit of a reply, so more events were waiting.
const FULL_BATCH_BYTES: u64 = 15 * MEGABYTE;

meters! {
    /// What all initial syncs and change streams record together.
    SYNCS: Syncs {
        scans: Timer = timer("initialSyncManager.collectionScanTime", "seconds", &[], Quantiles::Shown);
        catch_ups: Timer = timer("initialSyncManager.changeStreamTime", "seconds", &[], Quantiles::Shown);
        events: Arc<Counter> = counter("initialSyncManager.changeStreamTotalDocuments", &[]);
        fsyncs: Timer = timer("initialSyncManager.fsyncDuration", "seconds", &[("outcome", "success")], Quantiles::Hidden);
        failed_fsyncs: Timer = timer("initialSyncManager.fsyncDuration", "seconds", &[("outcome", "failure")], Quantiles::Hidden);
        opened_scans: Timer = timer("indexing.initialSyncCollectionScan.openScanDurations", "seconds", &[], Quantiles::Shown);
        scan_batches: Timer = timer("indexing.initialSyncCollectionScan.getMoreDurations", "seconds", &[], Quantiles::Shown);
        event_batches: Timer = timer("indexing.initialSyncChangeStream.getMoreDurations", "seconds", &[], Quantiles::Shown);
        steady_batches: Timer = timer("indexing.steadyStateChangeStream.getMoreDurations", "seconds", &[], Quantiles::Shown);
        steady_work: Timer = timer("indexing.steadyStateChangeStream.batchesInProgressTotalDurations", "seconds", &[], Quantiles::Shown);
        witnessed: Arc<Counter> = counter("indexing.steadyStateChangeStream.witnessedChangeStreamUpdates", &[("Scope", "replication")]);
        applicable: Arc<Counter> = counter("indexing.steadyStateChangeStream.applicableChangeStreamUpdates", &[("Scope", "replication")]);
        witnessed_in_sync: Arc<Counter> = counter("initialSyncManager.witnessedInitialSyncUpdates", &[("Scope", "replication")]);
        applicable_in_sync: Arc<Counter> = counter("initialSyncManager.applicableInitialSyncUpdates", &[("Scope", "replication")]);
        unexpected: Arc<Counter> = counter("indexing.steadyStateChangeStream.unexpectedBatchFailures", &[]);
    }
}

/// When a change stream event was read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// While an initial sync catches up with what changed during its scan.
    InitialSync,
    SteadyState,
}

/// An update with a post-image was read in `phase`; `applicable` when it changes what the index
/// uses.
pub fn witnessed(phase: Phase, applicable: bool) {
    let (witnessed, applicable_ones) = match phase {
        Phase::InitialSync => (&SYNCS.witnessed_in_sync, &SYNCS.applicable_in_sync),
        Phase::SteadyState => (&SYNCS.witnessed, &SYNCS.applicable),
    };
    witnessed.inc();
    applicable_ones.add(applicable.into());
}

/// The initial syncs that run now, by an id, what they fill, whether they scan in natural order
/// and since when (`InitialSyncQueue.initialSyncStartTimeMap`).
static RUNNING: Mutex<Vec<(u64, Filled, bool, Instant)>> = Mutex::new(Vec::new());
static NEXT_SYNC: AtomicU64 = AtomicU64::new(0);

/// Shows the initial syncs that run now, as the reference's time gauges and `syncDuration` long
/// task timers do.
pub fn show_running_syncs() {
    let fills = [Filled::Indexes, Filled::Views].map(|filled| {
        let gauge =
            |name: &str| gauge_in("seconds", &format!("initialsync.dispatcher.inProgressInitialSyncDuration{name}"), &[filled.tag()]);
        (filled, [gauge("Max"), gauge("Min"), gauge("Sum")])
    });
    let orders = [true, false].map(|is_natural| {
        let tags = [("scan_type", if is_natural { "natural_order" } else { "id_order" })];
        (is_natural, timer_without_unit("initialsync.dispatcher.syncDuration", &tags))
    });
    before_reading(Duration::ZERO, move || {
        let running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let ages = |keep: &dyn Fn(Filled, bool) -> bool| -> Vec<Duration> {
            running.iter().filter(|(_, filled, is_natural, _)| keep(*filled, *is_natural)).map(|sync| sync.3.elapsed()).collect()
        };
        for (filled, [max, min, sum]) in &fills {
            let ages = ages(&|other, _| other == *filled);
            max.set(ages.iter().max().unwrap_or(&Duration::ZERO).as_secs_f64());
            min.set(ages.iter().min().unwrap_or(&Duration::ZERO).as_secs_f64());
            sum.set(ages.iter().sum::<Duration>().as_secs_f64());
        }
        for (is_natural, timer) in &orders {
            let ages = ages(&|_, other| other == *is_natural);
            timer.0.show_running(ages.len(), ages.iter().sum(), ages.iter().max().copied().unwrap_or_default());
        }
    });
}

/// What replication fills: the indexes, or the materialized views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filled {
    Indexes,
    Views,
}

impl Filled {
    /// `metricsNamespacePrefix` of the replication type: the start of the names of its meters.
    pub fn prefix(self) -> &'static str {
        if self == Self::Indexes { "" } else { "autoEmbedding." }
    }

    fn tag(self) -> (&'static str, &'static str) {
        ("replicationType", if self == Self::Indexes { "DEFAULT" } else { "AUTO_EMBEDDING" })
    }
}

/// The states of replication by their names in the reference (`IndexManager.State`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Initializing,
    InitialSync,
    InitialSyncBackoff,
    SteadyState,
    SteadyStateShutDown,
    Failed,
    FailedExceeded,
    ShutDown,
}

const STATES: [Stage; 8] = [
    Stage::Initializing,
    Stage::InitialSync,
    Stage::InitialSyncBackoff,
    Stage::SteadyState,
    Stage::SteadyStateShutDown,
    Stage::Failed,
    Stage::FailedExceeded,
    Stage::ShutDown,
];

impl Stage {
    fn name(self) -> String {
        heck::ToShoutySnakeCase::to_shouty_snake_case(&*format!("{self:?}"))
    }
}

/// The meters of the replication into one index or view.
pub struct Replication {
    filled: Filled,
    states: Vec<Arc<Gauge>>,
    state: Stage,
    /// Counts this one in its state, until it is dropped.
    shown: Held,
    queued_syncs: Arc<Gauge>,
    queued_by_fill: Arc<Gauge>,
    running_syncs: Arc<Gauge>,
    resumed_syncs: Arc<Gauge>,
    pub scan: Arc<Batches>,
    pub catch_up: Arc<Batches>,
    /// What initial syncs read.
    synced_bytes: Arc<Counter>,
    pub steady: Arc<Batches>,
    pub fetches: Fetches,
    working: Arc<Gauge>,
    /// The time to apply an empty, a partial and a full batch.
    work: [Timer; 3],
    /// Turning the events of a batch in steady state into changes.
    decoded: Timer,
    /// Those of the index or view, which a target that is neither does not have.
    stream: Option<StreamMeters>,
}

/// The batches that replication reads for one type of index.
pub struct Batches {
    documents: Arc<Distribution>,
    bytes: Arc<Distribution>,
    fetched: Timer,
}

impl Batches {
    fn new(prefix: &str, of_type: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self {
            documents: summary(&format!("{prefix}batchTotalApplicableDocuments"), of_type),
            bytes: summary(&format!("{prefix}batchTotalApplicableBytes"), of_type),
            fetched: timer(&format!("{prefix}getMoreDurations"), "seconds", of_type, Quantiles::Hidden),
        })
    }

    pub fn fetched(&self, since: Instant) {
        self.fetched.since(since);
    }

    /// A batch was applied. Only one with documents is recorded, as in
    /// `ChangeStreamIndexManager.recordPerBatchMetrics` and `CollectionScanBatchMetrics`.
    fn applied(&self, documents: usize, bytes: u64) {
        if documents == 0 {
            return;
        }
        self.documents.record(documents.try_into().unwrap_or(u64::MAX));
        self.bytes.record(bytes);
    }
}

/// The requests for a batch of a change stream in steady state.
#[derive(Clone)]
pub struct Fetches {
    waiting: Arc<Gauge>,
    by_duration: Arc<Distribution>,
    of_type: Arc<Batches>,
    stream: Option<StreamMeters>,
}

impl Fetches {
    /// Records a request, which waits until `reply` is there.
    pub async fn record<T>(&self, reply: impl Future<Output = T>) -> T {
        let (started, waiting) = (Instant::now(), self.waiting.hold());
        let reply = reply.await;
        drop(waiting);
        SYNCS.steady_batches.since(started);
        self.by_duration.record(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
        self.of_type.fetched(started);
        self.stream.iter().for_each(|stream| stream.fetched(started));
        reply
    }

    /// A request that was asked for at `asked` gets its turn.
    pub fn scheduled(&self, asked: Instant) {
        self.stream.iter().for_each(|stream| stream.scheduled(asked));
    }

    /// The stream gave an event of `bytes`.
    pub fn event(&self, bytes: usize) {
        self.stream.iter().for_each(|stream| stream.event(bytes));
    }
}

impl Replication {
    pub fn new(filled: Filled, index_type: &str, stream: Option<StreamMeters>) -> Self {
        let own = [filled.tag()];
        let of_type = [("indexType", if filled == Filled::Indexes { replicated_type(index_type) } else { index_type })];
        let both = [("indexType", index_type), filled.tag()];
        // `InitialSyncQueue` and the steady state show these for every type of index from the start.
        for every_type in INDEX_TYPES {
            let tags = [("indexType", every_type), filled.tag()];
            [
                "initialsync.queue.queuedSyncs",
                "initialsync.dispatcher.inProgressSyncs",
                "indexing.steadyStateChangeStream.batchesInProgressTotal",
            ]
            .iter()
            .for_each(|name| drop(gauge(name, &tags)));
        }
        let (stats, states) = match filled {
            Filled::Indexes => ("index.stats.replication", "replication.mongodb.indexManagerState"),
            Filled::Views => ("embedding.materializedView.stats.replication", "replication.mongodb.matViewGeneratorState"),
        };
        let states: Vec<Arc<Gauge>> = STATES.iter().map(|state| gauge(states, &[("state", &state.name())])).collect();
        let work = |fullness| {
            let tags = [("fullness", fullness), filled.tag()];
            timer("indexing.steadyStateChangeStream.batchDurationsByFullness", "seconds", &tags, Quantiles::Shown)
        };
        let steady = Batches::new(&format!("{stats}.steadyState."), &of_type);
        Self {
            filled,
            state: Stage::Initializing,
            shown: gauge_of(&states, Stage::Initializing).hold(),
            states,
            queued_syncs: gauge("initialsync.queue.queuedSyncs", &both),
            queued_by_fill: gauge("initialsync.dispatcher.queuedSyncs", &own),
            running_syncs: gauge("initialsync.dispatcher.inProgressSyncs", &both),
            resumed_syncs: gauge("initialsync.dispatcher.inProgressResumedSyncs", &own),
            scan: Batches::new(&format!("{stats}.initialSync.collScan_"), &of_type),
            catch_up: Batches::new(&format!("{stats}.initialSync.changeStream_"), &of_type),
            synced_bytes: counter(&format!("{stats}.initialSync.totalApplicableBytes"), &of_type),
            fetches: Fetches {
                waiting: gauge("indexing.steadyStateChangeStream.getMoresInFlight", &own),
                by_duration: histogram_of_seconds("indexing.steadyStateChangeStream.getMoreDurationSeconds", &own, GET_MORE_SECONDS),
                of_type: steady.clone(),
                stream: stream.clone(),
            },
            steady,
            working: gauge("indexing.steadyStateChangeStream.batchesInProgressTotal", &both),
            work: ["empty", "partial", "full"].map(work),
            decoded: timer(&format!("{stats}.steadyState.decodingBatchDurations"), "seconds", &of_type, Quantiles::Hidden),
            stream,
        }
    }

    /// Another state, which also counts as a transition.
    pub fn enter(&mut self, state: Stage) {
        // `ReplicationIndexManager.transitionState` resets it when an initial sync ends.
        let ends_sync =
            matches!(self.state, Stage::InitialSync | Stage::InitialSyncBackoff) && matches!(state, Stage::SteadyState | Stage::ShutDown);
        if ends_sync {
            self.stream.iter().for_each(|stream| stream.resyncs.set(0.0));
        }
        if state != self.state {
            let tags = [("fromState", &*self.state.name()), ("toState", &*state.name())];
            count(&format!("{}.transitionState", self.manager()), &tags);
            (self.state, self.shown) = (state, gauge_of(&self.states, state).hold());
        }
    }

    /// Why the state that replication was in did not last (`ReplicationIndexManager.exceptions`).
    pub fn count_failure(&self, failure: &Failure) {
        let is_steady = self.state == Stage::SteadyState;
        let kind = match failure {
            Failure::Transient(_) if is_steady => "TRANSIENT",
            Failure::Transient(_) => "RESUMABLE_TRANSIENT",
            Failure::Resync(_) if is_steady => "NON_INVALIDATING_RESYNC",
            Failure::Resync(_) => "REQUIRES_RESYNC",
            Failure::Dropped => "DROPPED",
            Failure::DoesNotExist => "DOES_NOT_EXIST",
            Failure::ShutDown => "SHUT_DOWN",
            Failure::Exceeded(_) => "FIELD_EXCEEDED",
            Failure::NotableScan | Failure::Unexpected(_) | Failure::Rejected(_) | Failure::Fenced => "FAILED",
        };
        let code = if let Failure::Transient(cause) | Failure::Resync(cause) = failure { cause.code } else { 0 };
        let (cause, category) = match (failure, code) {
            (_, 1..) => (format!("MongoCommandException:{code}"), "mongod"),
            // A lost connection.
            (Failure::Transient(_), _) => ("MongoSocketReadException:-2".to_owned(), "mongod"),
            _ => ("None".to_owned(), "None"),
        };
        let class = if is_steady { "SteadyStateException" } else { "InitialSyncException" };
        count(
            &format!("{}.exceptions", self.manager()),
            &[("clazz", class), ("type", kind), ("cause", &cause), ("causeCategory", category)],
        );
    }

    /// The initial sync has to start again (`ReplicationIndexManager.scheduleResync`).
    pub fn resync(&self) {
        self.stream.iter().for_each(|stream| stream.resyncs.add(1.0));
    }

    /// The events of a batch in steady state, decoded from `started`, are changes.
    pub fn decoded(&self, started: Instant) {
        self.decoded.since(started);
    }

    /// The stream of an initial sync gave an event of `bytes`.
    pub fn event(&self, bytes: usize) {
        self.fetches.event(bytes);
    }

    /// An update was applied as a delete, for `reason`.
    pub fn to_delete(&self, reason: super::progress::UpdateToDelete) {
        self.stream.iter().for_each(|stream| stream.to_delete(reason));
    }

    /// An initial sync waits for a slot until the result is dropped.
    pub fn queued(&self) -> (Held, Held) {
        (self.queued_syncs.hold(), self.queued_by_fill.hold())
    }

    /// An initial sync starts. It runs until the result is dropped.
    pub fn start_sync(&self, is_natural: bool, is_resumed: bool) -> RunningSync {
        let scan_type = ("scan_type", if is_natural { "natural_order" } else { "id_order" });
        count("initialsync.dispatcher.collectionScan", &[scan_type, self.filled.tag()]);
        let id = NEXT_SYNC.fetch_add(1, Ordering::Relaxed);
        RUNNING.lock().unwrap_or_else(PoisonError::into_inner).push((id, self.filled, is_natural, Instant::now()));
        RunningSync {
            id,
            started: Instant::now(),
            time: timer("initialsync.dispatcher.completedSyncDuration", "seconds", &[scan_type], Quantiles::Hidden),
            _running: self.running_syncs.hold(),
            _resumed: is_resumed.then(|| self.resumed_syncs.hold()),
            bytes: self.synced_bytes.clone(),
            bytes_before: self.synced_bytes.get(),
        }
    }

    /// A batch of an initial sync was applied.
    pub fn synced(&self, batches: &Batches, documents: usize, bytes: u64) {
        batches.applied(documents, bytes);
        self.synced_bytes.add(bytes);
    }

    /// A batch of the change stream is applied while `work` runs, which gives its bytes.
    pub async fn apply<E>(&self, documents: usize, work: impl Future<Output = Result<u64, E>>) -> Result<(), E> {
        let (started, _working) = (Instant::now(), self.working.hold());
        let bytes = work.await?;
        self.steady.applied(documents, bytes);
        SYNCS.steady_work.since(started);
        let [empty, partial, full] = &self.work;
        let by_fullness = match (documents, bytes) {
            (0, _) => empty,
            (_, FULL_BATCH_BYTES..) => full,
            _ => partial,
        };
        by_fullness.since(started);
        Ok(())
    }

    fn manager(&self) -> &'static str {
        if self.filled == Filled::Indexes { "replicationIndexManager" } else { "materializedViewGenerator" }
    }
}

/// An initial sync that runs.
pub struct RunningSync {
    id: u64,
    started: Instant,
    time: Timer,
    _running: Held,
    _resumed: Option<Held>,
    bytes: Arc<Counter>,
    bytes_before: u64,
}

impl RunningSync {
    /// The sync is complete.
    pub fn finish(self) {
        let elapsed = self.started.elapsed();
        self.time.record(elapsed);
        let bytes = self.bytes.get().saturating_sub(self.bytes_before);
        let size = SIZES.iter().find(|(limit, _)| bytes < limit * MEGABYTE).map_or("gt_10GB", |(_, size)| size);
        let speed = histogram("initialSyncManager.completedSyncThroughputBytesPerSec", &[("sizeCategory", size)], BYTES_PER_SECOND);
        speed.record(bytes.saturating_mul(1000) / millis(elapsed).max(1));
    }
}

impl Drop for RunningSync {
    fn drop(&mut self) {
        RUNNING.lock().unwrap_or_else(PoisonError::into_inner).retain(|sync| sync.0 != self.id);
    }
}

fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// A batch of a change stream in steady state failed with `failure` (`SyncChangeStreamDispatcher`):
/// its getMore or its writes did. An event that ends the stream is not a failed batch.
pub fn batch_failed(failure: &Failure) {
    if is_failed_batch(failure) {
        SYNCS.unexpected.inc();
    }
}

fn is_failed_batch(failure: &Failure) -> bool {
    match failure {
        Failure::Transient(cause) | Failure::Resync(cause) => cause.code != STREAM_EVENT,
        Failure::Dropped | Failure::DoesNotExist | Failure::ShutDown => false,
        _ => true,
    }
}

/// `IndexTypeData.IndexTypeTag`.
const INDEX_TYPES: [&str; 4] = ["search", "search_auto_embedding", "vector_search", "vector_search_auto_embedding"];

/// The type of an index in the meters of its replication. Java makes them from the definition of
/// the index on its materialized view (`ReplicationMetricsUpdater`), which embeds nothing itself.
pub fn replicated_type(index_type: &str) -> &str {
    index_type.strip_suffix("_auto_embedding").unwrap_or(index_type)
}

fn gauge_of(states: &[Arc<Gauge>], state: Stage) -> Arc<Gauge> {
    let at = STATES.iter().position(|other| *other == state);
    at.and_then(|at| states.get(at)).cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replication::mongod::Cause;

    #[test]
    fn updates_read_during_an_initial_sync_are_counted_apart() {
        let (seen, applicable) = (SYNCS.witnessed_in_sync.get(), SYNCS.applicable_in_sync.get());
        witnessed(Phase::InitialSync, true);
        witnessed(Phase::InitialSync, false);
        assert!(SYNCS.witnessed_in_sync.get() >= seen + 2);
        assert!(SYNCS.applicable_in_sync.get() > applicable);
    }

    #[test]
    fn the_replication_of_an_auto_embedding_index_has_the_type_of_its_view_index() {
        let meters = Replication::new(Filled::Indexes, "vector_search_auto_embedding", None);
        meters.synced(&meters.scan, 2, 64);
        let text = crate::metrics::render();
        assert!(text.contains("\nmongot_index_stats_replication_initialSync_totalApplicableBytes_total{indexType=\"vector_search\"} "));
        assert!(
            !text.contains(
                "mongot_index_stats_replication_initialSync_totalApplicableBytes_total{indexType=\"vector_search_auto_embedding\"}"
            )
        );
        assert!(text.contains("mongot_initialsync_queue_queuedSyncs{indexType=\"search_auto_embedding\",replicationType=\"DEFAULT\"} 0.0"));
        assert_eq!(replicated_type("search_auto_embedding"), "search");
    }

    #[test]
    fn a_failed_get_more_counts_and_an_ending_event_does_not() {
        let before = SYNCS.unexpected.get();
        batch_failed(&Failure::Transient(Cause::own(6, "connection closed")));
        assert!(SYNCS.unexpected.get() > before);
        assert!(is_failed_batch(&Failure::Unexpected("write failed".to_owned())));
        assert!(!is_failed_batch(&Failure::Resync(Cause::own(STREAM_EVENT, "invalidate"))));
        assert!(!is_failed_batch(&Failure::Dropped));
    }

    #[test]
    fn only_batches_with_documents_are_recorded() {
        let batches = Batches::new("test.batches.", &[]);
        batches.applied(0, 0);
        batches.applied(3, 120);
        assert_eq!((batches.documents.count(), batches.bytes.count()), (1, 1));
    }

    #[test]
    fn the_resyncs_of_an_initial_sync_count_until_it_ends() {
        let index = crate::metrics::index::IndexMeters::new("6b52", crate::model::Generation::default(), "search");
        let mut meters = Replication::new(Filled::Indexes, "search", Some(index.progress.stream.clone()));
        meters.enter(Stage::InitialSync);
        meters.resync();
        meters.enter(Stage::InitialSyncBackoff);
        meters.enter(Stage::InitialSync);
        meters.resync();
        assert_eq!(index.progress.stream.resyncs.get(), 2.0);
        meters.enter(Stage::SteadyState);
        assert_eq!(index.progress.stream.resyncs.get(), 0.0);
    }

    #[test]
    fn a_state_is_shown_until_the_next_one() {
        let shown = |state: &str| gauge("replication.mongodb.matViewGeneratorState", &[("state", state)]).get();
        let before = (shown("INITIALIZING"), shown("FAILED_EXCEEDED"));
        let mut view = Replication::new(Filled::Views, "vector_search_auto_embedding", None);
        assert_eq!(shown("INITIALIZING"), before.0 + 1.0);
        view.enter(Stage::FailedExceeded);
        assert_eq!((shown("INITIALIZING"), shown("FAILED_EXCEEDED")), (before.0, before.1 + 1.0));
        drop(view);
        assert_eq!(shown("FAILED_EXCEEDED"), before.1);
    }
}
