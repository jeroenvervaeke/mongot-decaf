//! Keeps indexes and materialized views in step with their collections on mongod.
//!
//! One task per target runs a small state machine (`ReplicationIndexManager`): it reads the
//! target's committed position and then runs a fresh initial sync, resumes one, or follows the
//! change stream, and reacts to every failure with a backoff, a resync or a terminal status.

mod batch;
mod collection_counts;
mod durable;
mod initial_sync;
pub mod limits;
pub mod mongod;
mod oplog;
mod settings;
mod source;
mod steady;
mod sync_source;
mod synonyms;
mod target;
mod used_paths;
#[cfg(test)]
pub(crate) use target::tests::index_with;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use bson::{Document, Timestamp};

use crate::embedding::Embedder;
use crate::live::LiveIndex;
use crate::log::crash;
use crate::metrics::config::LIFECYCLE;
use crate::metrics::replication::{Phase, Replication, Stage};
use crate::metrics::view_writes::{PhaseWrites, ViewWrites};
use crate::model::Status;
use crate::panics;
#[cfg(test)]
pub use durable::until_closed;
pub use durable::{Position, ScanPosition};
use limits::Slots;
use mongod::{Cause, Failure, Member};
pub use settings::Settings;
pub use source::{Source, token_time};
pub use sync_source::{Clients, SyncSource};
pub use target::{IndexTarget, Rebuild, Target, first_id, record};

const MANAGER: &str = "com.xgen.mongot.replication.mongodb.ReplicationIndexManager";
pub const GENERATOR: &str = "com.xgen.mongot.replication.mongodb.autoembedding.MaterializedViewGenerator";
const BACKOFF: Duration = Duration::from_secs(30);
const INGRESS_RATE_LIMIT_EXCEEDED: i32 = 462;
const BSON_OBJECT_TOO_LARGE: i32 = 10334;
const QUERY_REJECTED_BY_SETTINGS: i32 = 411;
const CURSOR_NOT_FOUND: i32 = 43;
/// Change stream errors that need a new index while the current one keeps serving queries.
const NON_INVALIDATING_CODES: [i32; 4] = [136, 280, 286, BSON_OBJECT_TOO_LARGE];
pub(super) const NOTABLE_SCAN: &str = "Initial sync failed because collection scan is not allowed when notablescan is enabled. Disable notablescan and recreate the search index to proceed.";
const QUERY_REJECTED: &str = "Replication rejected by query settings: A replication command was blocked by an operation rejection filter (setQuerySettings with reject: true). The index will keep retrying until the rejection filter is removed. Remove the operation rejection filter for the affected query shape (removeQuerySettings) to allow replication to resume. Details: ";
const VIEW_PIPELINE_ERROR: &str = "View pipeline error: Replication encountered an error. Once the problem is fixed, indexing will resume automatically. Please examine details and make changes to documents or the view pipeline, if needed:";

const START_AT_UNKNOWN: &str = "BSON field 'aggregate.$_startAt' is an unknown field";
const RESUME_TOKEN_UNKNOWN: &str = "BSON field 'aggregate.$_requestResumeToken' is an unknown field";
const NATURAL_RETRY: &str = "naturalOrderScanRetry";
type Tags = &'static [(&'static str, &'static str)];
const ID_MISMATCHED: Tags = &[("reason", "initialSyncIdMismatched"), ("useNaturalOrderScan", "true")];
/// With these tags the reference also gives up on natural order for the index.
const QUERY_FAILED: Tags = &[("reason", "ServerQueryFailed"), ("useNaturalOrderScan", "false")];
/// Stands for every error code of mongod, on an index over a view.
const ANY_ON_A_VIEW: i32 = i32::MAX;

/// The causes of a resync that are counted or shown in the index status
/// (`ReplicationIndexManager.handleInitialSyncException`, case `REQUIRES_RESYNC`); the first
/// row that fits a cause wins. Columns: error code, text its message must contain, counter,
/// the counter's tags, status message that the error message is appended to.
#[rustfmt::skip]
const RESYNC_NOTES: [(i32, &str, &str, Tags, Option<&str>); 9] = [
    (mongod::INITIAL_SYNC_ID_MISMATCH, "",                   NATURAL_RETRY, ID_MISMATCHED, None),
    (mongod::UNSUPPORTED_VERSION,      "",                   NATURAL_RETRY, QUERY_FAILED,  None),
    (mongod::IDL_FAILED_TO_PARSE,      "Missing field",      NATURAL_RETRY, QUERY_FAILED,  None),
    (40415,                            START_AT_UNKNOWN,     NATURAL_RETRY, QUERY_FAILED,  None),
    (40415,                            RESUME_TOKEN_UNKNOWN, NATURAL_RETRY, QUERY_FAILED,  None),
    (BSON_OBJECT_TOO_LARGE,            "",                   "",            &[],           None),
    (QUERY_REJECTED_BY_SETTINGS, "", "queryRejectedBySettingsInitialSyncRetry",      &[], Some(QUERY_REJECTED)),
    (ANY_ON_A_VIEW, "", "viewPipelineRelatedInitialSyncRetry",          &[], Some(VIEW_PIPELINE_ERROR)),
    (291,           "", "retriedInitialSyncDueToNoQueryExecutionPlans", &[], None),
];

/// `ReplicationOptimeUpdater.DEFAULT_UPDATE_INTERVAL`.
const OPTIME_PERIOD: Duration = Duration::from_secs(10);
/// How soon after a commit another one runs while indexing pauses for memory: a commit moves the
/// vectors that it saves out of memory, to the files it writes them to.
const PAUSED_COMMIT_GAP: Duration = Duration::from_secs(10);

/// What every replicated index shares, or every replicated view.
pub struct Replicator {
    sync_source: SyncSource,
    settings: Settings,
    /// For the indexes that keep embeddings of texts themselves.
    embedder: Option<Arc<Embedder>>,
    directory: PathBuf,
    /// One permit per initial sync that may run at the same time; none while they are paused.
    initial_syncs: Slots,
    /// One per change stream that may be read at the same time.
    change_streams: Slots,
    synonym_syncs: Slots,
    /// One per batch of a materialized view that may be written at the same time.
    indexing: Option<Slots>,
    /// One per batch of change stream events that may be decoded at the same time.
    decoding: Slots,
    /// One per change stream of an auto-embedding index that may fetch at the same time.
    embedding_get_mores: Slots,
    /// The router of a sharded cluster, which synonym collections are read through, as they may
    /// live on another shard (`mongos synonym sync`).
    synonym_router: Option<mongod::Mongod>,
}

impl Replicator {
    pub fn new(sync_source: SyncSource, settings: Settings, data_path: &Path) -> Self {
        let slots = if settings.pause_all_initial_syncs { 0 } else { settings.concurrent_initial_syncs };
        Self {
            sync_source,
            embedder: None,
            directory: data_path.join("indexes"),
            initial_syncs: Slots::new("an initial sync to end", slots),
            change_streams: Slots::new("a turn to read the change stream", settings.concurrent_change_streams),
            synonym_syncs: Slots::new("a synonym sync to end", settings.concurrent_synonym_syncs),
            indexing: settings.indexing_threads.map(|threads| Slots::new("a turn to write a batch of a materialized view", threads)),
            decoding: Slots::new("a turn to decode change stream events", settings.decoding_threads),
            embedding_get_mores: Slots::new("a turn to fetch the change stream of an auto-embedding index", settings.embedding_get_mores),
            synonym_router: None,
            settings,
        }
    }

    pub fn with_embedder(self, embedder: Option<Arc<Embedder>>) -> Self {
        Self { embedder, ..self }
    }

    pub fn with_synonym_router(self, synonym_router: Option<mongod::Mongod>) -> Self {
        Self { synonym_router, ..self }
    }

    /// Fills `index` with the documents that are stored of it, so that it can serve queries.
    /// Without a result the index has failed.
    pub async fn open(&self, index: &Arc<LiveIndex>) -> Option<IndexTarget> {
        let path = self.store_path(index);
        let started = Instant::now();
        let opened = IndexTarget::open(&path, index.clone(), self.settings.field_limit).await;
        LIFECYCLE.initialized.since(started);
        index.loaded.store(true, Ordering::Relaxed);
        let failed = |e| {
            LIFECYCLE.failed_initializations.inc();
            index.set_status(Status::Failed, Some(format!("replication failed (action=drop): {e:#}")));
        };
        let mut target = opened.map_err(failed).ok()?;
        index.store_closed.set(target.store.closed()).ok();
        target.embedder.clone_from(&self.embedder);
        Some(target)
    }

    /// Replicates the index of `target` from its collection, or from `view`, until it ends for good.
    pub async fn run(self: Arc<Self>, target: IndexTarget, view: Option<Source>) {
        let index = target.index.clone();
        let source = view.unwrap_or_else(|| Source::new(&index.entry, &self.settings.excluded_change_stream_fields));
        let store = target.store.clone();
        let embeds = index.embedding.is_some() || !index.texts.is_empty();
        let replication = self.clone().replicate(source, target, self.settings.natural_order_scan, embeds, false);
        let synonyms = async {
            if let Some(router) = &self.synonym_router {
                return synonyms::sync(router, &self.synonym_syncs, &index).await;
            }
            let mut sync_source = self.sync_source.clone();
            loop {
                let member = sync_source.member().await;
                tokio::select! {
                    () = synonyms::sync(&member.sync, &self.synonym_syncs, &index) => return,
                    () = sync_source.replaced() => {}
                }
            }
        };
        tokio::join!(replication, synonyms, async {
            // `PeriodicIndexCommitter`. A graceful stop does not commit.
            let (interval, mut last) = (self.settings.commit_interval, Instant::now());
            loop {
                tokio::time::sleep(interval.min(Duration::from_secs(1))).await;
                let is_due = last.elapsed() >= interval || (crate::memory::paused() && last.elapsed() >= PAUSED_COMMIT_GAP);
                if !is_due {
                    continue;
                }
                last = Instant::now();
                if matches!(index.status(), Status::InitialSync | Status::Steady | Status::RecoveringNonTransient) {
                    store.commit("Unexpected Exception: Failed to commit index").await.ok();
                }
            }
        });
    }

    /// Keeps the materialized view `target` in step with `source` until it ends for good, with
    /// scans in `_id` order.
    pub async fn run_in_id_order(self: Arc<Self>, source: Source, target: impl Target) {
        self.replicate(source, target, false, true, true).await;
    }

    /// Runs the state machine, from the committed position again on every new sync source.
    /// `embeds` is true for an auto-embedding index, whose change stream waits for its turn
    /// among those of the other ones. `for_views` when it writes a materialized view.
    async fn replicate(self: Arc<Self>, source: Source, target: impl Target, natural_order_supported: bool, embeds: bool, for_views: bool) {
        let mut sync_source = self.sync_source.clone();
        let member_of = |member: Member| if for_views { member.for_views() } else { member };
        let member = member_of(sync_source.member().await);
        let mode_checked = Instant::now();
        let embedding_get_mores = embeds.then(|| self.embedding_get_mores.clone());
        let meters = Replication::new(self.settings.filled, target.index_type(), target.stream_meters());
        let view_writes = source.has_partial_updates().then(|| PhaseWrites::new(target.index_type()));
        let mut manager = Manager {
            shared: self,
            member,
            target,
            source,
            natural_order_supported,
            indexed_fields: None,
            mode_checked,
            embedding_get_mores,
            meters,
            view_writes,
        };
        loop {
            tokio::select! {
                () = manager.run() => return,
                () = sync_source.replaced() => {}
            }
            manager.member = member_of(sync_source.member().await);
        }
    }

    /// Deletes what is stored of every index generation but `kept`, and those of the indexes in
    /// `unreadable`, whose definition may become readable again.
    pub fn sweep(&self, kept: &[Arc<LiveIndex>], unreadable: &[ObjectId]) {
        let kept: Vec<PathBuf> =
            kept.iter().map(|index| self.store_path(index)).flat_map(|path| [path.with_extension("segments"), path]).collect();
        let is_kept =
            |name: &String| kept.contains(&self.directory.join(name)) || unreadable.iter().any(|id| name.starts_with(&id.to_hex()));
        for name in self.stored_files().into_iter().filter(|name| !is_kept(name)) {
            let path = self.directory.join(name);
            let removed = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
            if let Err(e) = removed {
                LIFECYCLE.failed_drops.inc();
                crate::warn!(MANAGER, "Failed to delete a dropped index", "error" => e.to_string());
            }
        }
    }

    /// No directory means that nothing is stored yet.
    fn stored_files(&self) -> Vec<String> {
        let files = std::fs::read_dir(&self.directory).into_iter().flatten().flatten();
        files.filter_map(|file| file.file_name().into_string().ok()).collect()
    }

    /// The size of what is stored of an index.
    pub fn stored_bytes(&self, index: &LiveIndex) -> u64 {
        let path = self.store_path(index);
        let saved = std::fs::read_dir(path.with_extension("segments")).into_iter().flatten().flatten();
        let saved: u64 = saved.filter_map(|file| file.metadata().ok()).map(|file| file.len()).sum();
        std::fs::metadata(path).map_or(0, |file| file.len()) + saved
    }

    /// Asks the sync source every ten seconds for its newest position, which tells how far the
    /// indexes that `live` gives are behind (`ReplicationOptimeUpdater`).
    pub async fn watch_optime(&self, live: impl Fn() -> Vec<Arc<LiveIndex>>) {
        let mut source = self.sync_source.clone();
        let failed = crate::metrics::counter("replicationOptimeUpdaterError", &[]);
        loop {
            let member = source.member().await;
            match member.optime.majority_optime().await {
                Ok(optime) => {
                    live().iter().for_each(|index| index.meters.set_possible(optime));
                    if oplog::measure(&member.optime, optime).await.is_err() {
                        failed.inc();
                    }
                }
                Err(_) => failed.inc(),
            }
            tokio::time::sleep(OPTIME_PERIOD).await;
        }
    }

    /// Shows the documents of the collection of every index next to those of the index, every hour.
    pub async fn watch_collection_counts(&self, live: impl Fn() -> Vec<Arc<LiveIndex>>) {
        collection_counts::watch(self.sync_source.clone(), live).await;
    }

    pub(crate) fn store_path(&self, index: &LiveIndex) -> PathBuf {
        self.directory.join(format!("{}.{}.redb", index.entry.index_id.to_hex(), index.number))
    }
}

/// What the state machine does next.
enum Step {
    /// Clear the index and sync from scratch.
    Fresh,
    /// Continue from the stored position.
    Resume,
    Follow(Document),
    Stop,
}

/// The state machine of one target.
struct Manager<T> {
    shared: Arc<Replicator>,
    member: Member,
    target: T,
    source: Source,
    /// Off once mongod rejected a natural-order scan, until the process restarts.
    natural_order_supported: bool,
    /// Whether the steady-state stream projects the indexed fields; `None` until decided.
    indexed_fields: Option<bool>,
    mode_checked: Instant,
    /// The turns of auto-embedding indexes to fetch from their change stream; `None` for others.
    embedding_get_mores: Option<Slots>,
    meters: Replication,
    /// How the updates of the source of a materialized view are written; `None` for others.
    view_writes: Option<PhaseWrites>,
}

impl<T: Target> Manager<T> {
    /// `phase` starts to apply change stream events. The reference counts a view it cannot follow
    /// once per run of a phase.
    fn writes_start(&self, phase: Phase) {
        let writes = self.view_writes.as_ref().map(|writes| writes.of(phase));
        writes.filter(|_| self.source.has_unbounded_view()).into_iter().for_each(ViewWrites::unbounded_view);
    }

    async fn run(&mut self) {
        if crate::disk::replication_paused() {
            self.wait_until_unpaused().await;
        }
        let mut step = Step::Resume;
        loop {
            let taken = async {
                match step {
                    Step::Fresh => self.initial_sync(None).await,
                    Step::Resume => self.resume().await,
                    Step::Follow(token) => self.steady(token).await,
                    Step::Stop => Step::Stop,
                }
            };
            step = match panics::caught(MANAGER, taken).await {
                Ok(Step::Stop) => return,
                Ok(next) => next,
                // A document that cannot be indexed would panic again, so nothing is retried.
                Err(panic) => {
                    crate::error!(MANAGER, "Failing due to unexpected error.", "indexId" => self.source.index_id.to_hex(), "error" => panic);
                    self.end(Failure::Unexpected(panic)).await
                }
            };
        }
    }

    /// Continues from the last committed position. Waits for a commit that is still running.
    async fn resume(&mut self) -> Step {
        match self.target.position().await {
            Some(Position::Exceeded(reason)) => self.end(Failure::Exceeded(reason)).await,
            Some(Position::Dropped) => self.end(Failure::Dropped).await,
            Some(Position::CollectionNotFound) => self.end(Failure::DoesNotExist).await,
            Some(Position::Steady(collection, token)) => {
                self.source.collection = collection;
                Step::Follow(token)
            }
            // A natural-order position is useless to an `_id`-order scan: start over.
            Some(Position::InitialSync(reached, scan)) if self.natural_order_supported || matches!(scan, ScanPosition::Id(_)) => {
                self.initial_sync(Some((reached, scan))).await
            }
            Some(Position::InitialSync(..)) | None => Step::Fresh,
        }
    }

    /// Shows the stored state of the index while the data volume is too full to replicate
    /// (`MongoDbNoOpReplicationManager`).
    async fn wait_until_unpaused(&mut self) {
        let (status, message) = match self.target.position().await {
            Some(Position::Exceeded(reason)) => (Status::Failed, Some(Failure::Exceeded(reason).to_string())),
            Some(Position::Dropped | Position::CollectionNotFound) => (Status::DoesNotExist, None),
            Some(Position::InitialSync(..)) => (Status::InitialSync, None),
            Some(Position::Steady(..)) => (Status::Steady, None),
            None => (Status::NotStarted, None),
        };
        self.target.set_status(status, message).await;
        while crate::disk::replication_paused() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Waits for a free initial sync slot, resolves the collection and syncs.
    async fn initial_sync(&mut self, resume: Option<(Timestamp, ScanPosition)>) -> Step {
        self.target.set_status(Status::NotStarted, None).await;
        if crate::disk::initial_sync_paused() {
            crate::info!(MANAGER, &format!("Initial sync is paused. Retrying in {} milliseconds", BACKOFF.as_millis()));
            tokio::time::sleep(BACKOFF).await;
            return Step::Resume;
        }
        let shared = self.shared.clone();
        let synced = async {
            if resume.is_none() {
                self.target.clear(None).await;
            }
            if shared.settings.paused_index_ids.contains(&self.source.index_id) {
                // `InitialSyncQueue.doEnqueue` refuses the index; it stays as it is.
                return std::future::pending().await;
            }
            let queued = self.meters.queued();
            let _slot = shared.initial_syncs.take().await;
            drop(queued);
            self.meters.enter(Stage::InitialSync);
            self.source.collection = self.current_name().await?.ok_or(Failure::DoesNotExist)?;
            self.target.set_status(Status::InitialSync, None).await;
            // An `_id`-order position can only be continued in `_id` order.
            let id_order = matches!(resume, Some((_, ScanPosition::Id(_))));
            let is_natural = self.natural_order_supported && !id_order;
            let running = self.meters.start_sync(is_natural, resume.is_some());
            let token = self.sync(resume, is_natural).await?;
            running.finish();
            Ok(token)
        };
        let failure = match synced.await {
            Ok(token) => return Step::Follow(token),
            Err(failure) => failure,
        };
        self.target.failed(Status::InitialSync);
        self.meters.count_failure(&failure);
        self.meters.enter(Stage::InitialSyncBackoff);
        let definition = self.source.definition.clone();
        // `ReplicationIndexManager.handleInitialSyncException`.
        match failure {
            Failure::Resync(cause) => {
                self.meters.resync();
                crate::info!(MANAGER, &format!("Error while trying to sync {definition}. Retrying in {} seconds", BACKOFF.as_secs()), "stack_trace" => cause.to_string());
                cause.count_overload("initialSync");
                let fits = |(code, text, ..): &&(i32, &str, &str, Tags, Option<&str>)| {
                    let any_on_a_view = *code == ANY_ON_A_VIEW && self.source.is_view() && cause.code > 0;
                    (any_on_a_view || *code == cause.code) && cause.message.contains(text)
                };
                if let Some((_, _, counter, tags, shown)) = RESYNC_NOTES.iter().find(fits) {
                    if !counter.is_empty() {
                        count(counter, tags);
                    }
                    let shown = shown.map(|text| format!("{text}{}", cause.message));
                    self.target.set_status(Status::InitialSync, shown).await;
                    self.natural_order_supported &= *tags != QUERY_FAILED;
                }
                tokio::time::sleep(BACKOFF).await;
                Step::Fresh
            }
            Failure::Transient(cause) => {
                let backoff = self.backoff(&cause);
                crate::info!(MANAGER, &format!("Transient error while trying to sync {definition}. Retrying in {} milliseconds", backoff.as_millis()), "stack_trace" => cause.to_string());
                cause.count_overload("initialSync");
                tokio::time::sleep(backoff).await;
                Step::Resume
            }
            Failure::Fenced => resync_fenced_view(),
            terminal => {
                crate::info!(MANAGER, "Initial sync ended", "indexId" => self.source.index_id.to_hex(), "reason" => terminal.to_string());
                if matches!(terminal, Failure::NotableScan) {
                    count("failedInitialSyncDueToNotablescan", &[]);
                }
                self.end(terminal).await
            }
        }
    }

    /// Follows the change stream; only an event or a lost oplog position makes its failure
    /// more than transient (`ReplicationIndexManager.handleSteadyStateException`).
    async fn steady(&mut self, token: Document) -> Step {
        check_token(&token);
        self.target.set_status(Status::Steady, None).await;
        self.meters.enter(Stage::SteadyState);
        let failure = self.follow(token).await;
        self.target.failed(Status::Steady);
        self.meters.count_failure(&failure);
        self.meters.enter(Stage::SteadyStateShutDown);
        match failure {
            Failure::Transient(cause) | Failure::Resync(cause) => {
                cause.count_overload("steadyState");
                match cause.code {
                    mongod::STREAM_EVENT => Step::Fresh,
                    code if NON_INVALIDATING_CODES.contains(&code) => self.rebuild(&cause.to_string()).await,
                    _ => {
                        // The status tells the user what to fix while the stream is retried.
                        for (counter, text) in transient_notes(cause.code, self.source.is_view()) {
                            count(counter, &[]);
                            let shown = format!("{text}{}", cause.message);
                            self.target.set_status(Status::RecoveringTransient, Some(shown)).await;
                        }
                        let backoff = self.backoff(&cause);
                        crate::info!(MANAGER, &format!("Witnessed transient error. Trying to resume in {} milliseconds.", backoff.as_millis()), "stack_trace" => cause.to_string());
                        tokio::time::sleep(backoff).await;
                        Step::Resume
                    }
                }
            }
            rejected @ Failure::Rejected(_) => self.rebuild(&rejected.to_string()).await,
            Failure::Fenced => resync_fenced_view(),
            terminal => self.end(terminal).await,
        }
    }

    async fn rebuild(&mut self, reason: &str) -> Step {
        match self.target.rebuild(reason).await {
            Rebuild::InPlace => Step::Fresh,
            Rebuild::Elsewhere => Step::Stop,
        }
    }

    /// Ends replication for good after a failure that no retry helps: the index is emptied
    /// and a marker in the store tells a restart why.
    async fn end(&mut self, failure: Failure) -> Step {
        let (status, marker) = match &failure {
            Failure::Dropped => (Status::DoesNotExist, Some(Position::Dropped)),
            Failure::DoesNotExist => (Status::DoesNotExist, Some(Position::CollectionNotFound)),
            Failure::Exceeded(reason) => (Status::Failed, Some(Position::Exceeded(reason.clone()))),
            _ => (Status::Failed, None),
        };
        self.meters.enter(match failure {
            Failure::Exceeded(_) => Stage::FailedExceeded,
            _ if status == Status::Failed => Stage::Failed,
            _ => Stage::ShutDown,
        });
        let message = (status == Status::Failed).then(|| failure.to_string());
        self.target.set_status(status, message).await;
        self.target.clear(marker).await;
        Step::Stop
    }

    /// Fails unless the collection still has the name this attempt reads from. A new name is
    /// kept, so the next attempt reads from it.
    async fn check_collection_name(&mut self) -> Result<(), Failure> {
        match self.current_name().await? {
            None => Err(Failure::Dropped),
            Some(name) if name == self.source.collection => Ok(()),
            Some(name) => {
                self.source.collection = name;
                Err(Failure::Resync(Cause::own(mongod::STREAM_EVENT, "collection name changed")))
            }
        }
    }

    async fn current_name(&self) -> Result<Option<String>, Failure> {
        let (database, uuid) = (&self.source.database, self.source.collection_uuid);
        self.member.sync.collection_name(database, uuid).await
    }

    /// How long to wait before a retry. Also remembers what mongod did not understand.
    fn backoff(&mut self, cause: &Cause) -> Duration {
        if cause.rejects_match_collection_uuid() {
            count("matchCollectionUUIDForUpdateLookupNotSupported", &[]);
            self.source.match_collection_uuid = false;
        }
        match cause.code {
            INGRESS_RATE_LIMIT_EXCEEDED => self.shared.settings.rate_limit_backoff.mul_f64(rand::random_range(0.0..=1.0)),
            _ => BACKOFF,
        }
    }
}

fn resync_fenced_view() -> Step {
    crate::info!(GENERATOR, "Fenced by a newer leader; resyncing in place (static leader election)");
    Step::Fresh
}

/// Ends the process for a resume token that cannot be decoded: going on from anywhere else could
/// miss changes.
fn check_token(token: &Document) {
    if token_time(token).is_none() {
        crash("failed to parse resume token", token);
    }
}

/// The counters and status messages of an error that steady state retries, the message that
/// stays last. A cursor that mongod no longer has says nothing about the view.
fn transient_notes(cause: i32, is_view: bool) -> impl Iterator<Item = (&'static str, &'static str)> {
    let blames_view = is_view && cause > 0 && cause != CURSOR_NOT_FOUND && !mongod::RETRYABLE_CODES.contains(&cause);
    let view = blames_view.then_some(("viewPipelineRelatedSteadyStateRetry", VIEW_PIPELINE_ERROR));
    let rejected = (cause == QUERY_REJECTED_BY_SETTINGS).then_some(("queryRejectedBySettingsSteadyStateRetry", QUERY_REJECTED));
    view.into_iter().chain(rejected)
}

/// True when the conformance suite turned this static feature flag on.
fn flag(name: &str) -> bool {
    crate::overrides::feature_flag(name) == Some(true)
}

fn count(name: &str, tags: &[(&str, &str)]) {
    crate::metrics::count(&format!("replicationIndexManager.{name}"), tags);
}

#[cfg(test)]
mod many_indexes_tests;
#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use bson::{Document, Timestamp, doc};

    use super::*;
    use crate::fake_mongod::{self, cursor, hello};
    use crate::replication::mongod::{Member, Mongod};

    /// Answers the optime and oplog reads, with the values of the oplog window test, and
    /// remembers the commands it got.
    #[derive(Default)]
    struct Optimes(std::sync::Mutex<Vec<String>>);

    impl fake_mongod::Answer for Optimes {
        async fn answer(&self, command: Document, address: SocketAddr) -> Document {
            let name = command.keys().next().cloned().unwrap_or_default();
            self.0.lock().unwrap().push(name.clone());
            match name.as_str() {
                "replSetGetStatus" => doc! {"optimes": {"readConcernMajorityOpTime": {"ts": Timestamp { time: 1216, increment: 1 }}}},
                "find" => cursor(0, vec![doc! {"ts": Timestamp { time: 1000, increment: 3 }}]),
                _ => hello(address),
            }
        }
    }

    #[tokio::test]
    async fn the_optime_is_read_with_the_client_of_its_own() {
        let (sync, optime) = (Arc::new(Optimes::default()), Arc::new(Optimes::default()));
        let sync_client = fake_mongod::client(fake_mongod::start(sync.clone()).await, 1);
        let optime_client = fake_mongod::client(fake_mongod::start(optime.clone()).await, 1);
        let member = Member::new("member".into(), sync_client.clone(), Mongod::new(sync_client)).with_optime(optime_client);
        let replicator = Replicator::new(SyncSource::fixed(member), Settings::of_tests(), Path::new("/nonexistent"));
        let read = || optime.0.lock().unwrap().iter().filter(|name| *name == "replSetGetStatus" || *name == "find").count();
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = replicator.watch_optime(Vec::new) => {}
                () = async { while read() < 2 { tokio::time::sleep(Duration::from_millis(20)).await } } => {}
            }
        })
        .await;
        assert_eq!(read(), 2);
        assert!(!sync.0.lock().unwrap().iter().any(|name| name == "replSetGetStatus" || name == "find"));
    }

    #[rstest::rstest]
    #[case::no_view(96, false, &[])]
    #[case::view(96, true, &[VIEW_PIPELINE_ERROR])]
    #[case::retryable_on_a_view(91, true, &[])]
    #[case::lost_cursor_on_a_view(CURSOR_NOT_FOUND, true, &[])]
    #[case::rejected(QUERY_REJECTED_BY_SETTINGS, false, &[QUERY_REJECTED])]
    #[case::rejected_on_a_view(QUERY_REJECTED_BY_SETTINGS, true, &[VIEW_PIPELINE_ERROR, QUERY_REJECTED])]
    fn explains_a_transient_error(#[case] cause: i32, #[case] is_view: bool, #[case] messages: &[&str]) {
        assert_eq!(transient_notes(cause, is_view).map(|(_, text)| text).collect::<Vec<_>>(), messages);
    }

    #[test]
    fn a_resume_token_that_cannot_be_decoded_ends_the_process() {
        check_token(&bson::doc! {"_data": "8200000001000000022B0229296E04"});
        crate::log::tests::assert_crashes("replication::tests::checks_a_broken_token", "failed to parse resume token");
    }

    #[test]
    #[ignore = "ends the process"]
    fn checks_a_broken_token() {
        check_token(&bson::doc! {"_data": "not hex"});
    }
}
