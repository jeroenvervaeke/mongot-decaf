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
mod manager;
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

use crate::embedding::Embedder;
use crate::live::LiveIndex;
use crate::metrics::config::LIFECYCLE;
use crate::metrics::replication::Replication;
use crate::metrics::view_writes::PhaseWrites;
use crate::model::Status;
#[cfg(test)]
pub use durable::until_closed;
pub use durable::{Position, ScanPosition};
use limits::Slots;
use manager::{Manager, flag};
use mongod::Member;
pub use settings::Settings;
pub use source::{Source, token_time};
pub use sync_source::{Clients, SyncSource};
pub use target::{IndexTarget, Rebuild, Target, first_id, record};

const MANAGER: &str = "com.xgen.mongot.replication.mongodb.ReplicationIndexManager";
pub const GENERATOR: &str = "com.xgen.mongot.replication.mongodb.autoembedding.MaterializedViewGenerator";
pub(super) const NOTABLE_SCAN: &str = "Initial sync failed because collection scan is not allowed when notablescan is enabled. Disable notablescan and recreate the search index to proceed.";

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

#[cfg(test)]
mod many_indexes_tests;
#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use bson::{Document, Timestamp, doc};

    use super::manager::{CURSOR_NOT_FOUND, QUERY_REJECTED, QUERY_REJECTED_BY_SETTINGS, VIEW_PIPELINE_ERROR, check_token, transient_notes};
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

    /// A collection `movies` of one document, which an `_id`-order scan reads.
    struct OneDocument;

    impl fake_mongod::Answer for OneDocument {
        async fn answer(&self, command: Document, address: SocketAddr) -> Document {
            match command.keys().next().map(String::as_str) {
                Some("listCollections") => cursor(0, vec![doc! {"name": "movies", "type": "collection"}]),
                Some("replSetGetStatus") => doc! {"optimes": {"readConcernMajorityOpTime": {"ts": fake_mongod::NOW}}},
                Some("aggregate") => cursor(0, vec![doc! {"_id": 1, "title": "heat"}]),
                _ => hello(address),
            }
        }
    }

    /// A batch that a shutdown interrupts leaves the store as it was, so that a restart syncs the
    /// index again instead of taking it for dropped (`ReplicationIndexManager`, case `SHUT_DOWN`).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shutdown_during_the_initial_sync_writes_nothing_into_the_store() {
        let data = crate::scratch::Scratch::new("replication-shutdown");
        let client = fake_mongod::client(fake_mongod::start(Arc::new(OneDocument)).await, 2);
        let member = Member::new("member".into(), client.clone(), Mongod::new(client));
        let replicator = Arc::new(Replicator::new(SyncSource::fixed(member), Settings::of_tests(), &data));
        let index = target::tests::index_with(bson::oid::ObjectId::new());
        let target = replicator.open(&index).await.unwrap();
        let store = target.store.clone();
        index.retired.store(true, Ordering::Relaxed);
        let source = Source::new(&index.entry, &[]);
        tokio::time::timeout(Duration::from_secs(60), replicator.run_in_id_order(source, target)).await.unwrap();
        assert_eq!(store.committed_position().await, None);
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
