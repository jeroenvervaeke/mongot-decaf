//! The state machine of one target (`ReplicationIndexManager`): what it does next after its
//! committed position, every step of a sync, and how it answers each failure.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bson::{Document, Timestamp};

use super::durable::{Position, ScanPosition};
use super::limits::Slots;
use super::mongod::{self, Cause, Failure, Member};
use super::{GENERATOR, MANAGER, Rebuild, Replicator, Source, Target, token_time};
use crate::log::crash;
use crate::metrics::replication::{Phase, Replication, Stage};
use crate::metrics::view_writes::{PhaseWrites, ViewWrites};
use crate::model::Status;
use crate::panics;

const BACKOFF: Duration = Duration::from_secs(30);
const INGRESS_RATE_LIMIT_EXCEEDED: i32 = 462;
const BSON_OBJECT_TOO_LARGE: i32 = 10334;
pub(super) const QUERY_REJECTED_BY_SETTINGS: i32 = 411;
pub(super) const CURSOR_NOT_FOUND: i32 = 43;
/// Change stream errors that need a new index while the current one keeps serving queries.
const NON_INVALIDATING_CODES: [i32; 4] = [136, 280, 286, BSON_OBJECT_TOO_LARGE];
pub(super) const QUERY_REJECTED: &str = "Replication rejected by query settings: A replication command was blocked by an operation rejection filter (setQuerySettings with reject: true). The index will keep retrying until the rejection filter is removed. Remove the operation rejection filter for the affected query shape (removeQuerySettings) to allow replication to resume. Details: ";
pub(super) const VIEW_PIPELINE_ERROR: &str = "View pipeline error: Replication encountered an error. Once the problem is fixed, indexing will resume automatically. Please examine details and make changes to documents or the view pipeline, if needed:";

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
pub(super) struct Manager<T> {
    pub(super) shared: Arc<Replicator>,
    pub(super) member: Member,
    pub(super) target: T,
    pub(super) source: Source,
    /// Off once mongod rejected a natural-order scan, until the process restarts.
    pub(super) natural_order_supported: bool,
    /// Whether the steady-state stream projects the indexed fields; `None` until decided.
    pub(super) indexed_fields: Option<bool>,
    pub(super) mode_checked: Instant,
    /// The turns of auto-embedding indexes to fetch from their change stream; `None` for others.
    pub(super) embedding_get_mores: Option<Slots>,
    pub(super) meters: Replication,
    /// How the updates of the source of a materialized view are written; `None` for others.
    pub(super) view_writes: Option<PhaseWrites>,
}

impl<T: Target> Manager<T> {
    /// `phase` starts to apply change stream events. The reference counts a view it cannot follow
    /// once per run of a phase.
    pub(super) fn writes_start(&self, phase: Phase) {
        let writes = self.view_writes.as_ref().map(|writes| writes.of(phase));
        writes.filter(|_| self.source.has_unbounded_view()).into_iter().for_each(ViewWrites::unbounded_view);
    }

    pub(super) async fn run(&mut self) {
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
            // `ReplicationIndexManager`, case `SHUT_DOWN`: no more work, and no marker.
            Failure::ShutDown => Step::Stop,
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
            Failure::ShutDown => Step::Stop,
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
    pub(super) async fn check_collection_name(&mut self) -> Result<(), Failure> {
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
pub(super) fn check_token(token: &Document) {
    if token_time(token).is_none() {
        crash("failed to parse resume token", token);
    }
}

/// The counters and status messages of an error that steady state retries, the message that
/// stays last. A cursor that mongod no longer has says nothing about the view.
pub(super) fn transient_notes(cause: i32, is_view: bool) -> impl Iterator<Item = (&'static str, &'static str)> {
    let blames_view = is_view && cause > 0 && cause != CURSOR_NOT_FOUND && !mongod::RETRYABLE_CODES.contains(&cause);
    let view = blames_view.then_some(("viewPipelineRelatedSteadyStateRetry", VIEW_PIPELINE_ERROR));
    let rejected = (cause == QUERY_REJECTED_BY_SETTINGS).then_some(("queryRejectedBySettingsSteadyStateRetry", QUERY_REJECTED));
    view.into_iter().chain(rejected)
}

/// True when the conformance suite turned this static feature flag on.
pub(super) fn flag(name: &str) -> bool {
    crate::overrides::feature_flag(name) == Some(true)
}

pub(super) fn count(name: &str, tags: &[(&str, &str)]) {
    crate::metrics::count(&format!("replicationIndexManager.{name}"), tags);
}
