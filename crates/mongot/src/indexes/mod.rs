//! The indexes this server builds and serves, kept in step with the catalog on mongod.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use bson::oid::ObjectId;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::definition::IndexKind;
use crate::embedding::view;
use crate::embedding::views::Views;
use crate::journal::{Build, Journal, Role};
use crate::live::LiveIndex;
use crate::metrics::{before_reading, config};
use crate::model::{self, CatalogEntry, Detail, Status};
use crate::panics;
use crate::replication::{Position, Replicator, Source};
use crate::store::{DATABASE, Store};
use crate::stored::{StoredDefinition, UnknownFields};

/// Runs `$work` every `$period` until the task is aborted. A run is skipped while mongod's
/// topology does not match the configuration, and a failed run is repeated in full.
macro_rules! every {
    ($period:expr, $topology:expr, $logger:expr, $work:expr) => {
        loop {
            let done = match $topology.require_match().await {
                Ok(()) => $work.await.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(error) = done {
                crate::warn!($logger, "Periodic catalog work failed, will retry on next run.", "error" => error);
            }
            tokio::time::sleep($period).await;
        }
    };
}

pub mod metadata;
pub mod monitor;
mod plan;

/// How old the meters of what an index holds may be.
const MEASURE_PERIOD: Duration = Duration::from_secs(5);
/// How often a server looks for a materialized view that another one writes.
const VIEW_WAIT: Duration = Duration::from_secs(1);
/// How long a shutdown waits for the store of an index, and of an auto-embedding index.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const EMBEDDING_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(300);
const CONFIG_MANAGER: &str = "com.xgen.mongot.config.manager.DefaultConfigManager";
const REPLICATION_MANAGER: &str = "com.xgen.mongot.replication.mongodb.MongoDbReplicationManager";
/// Only what replicates an index can fail on its own; nothing is left to do that for a panic around it.
const REPLICATION_FAILED: &str = "failed to replicate an index";

/// A catalog row whose definition this mongot cannot parse, with the parse error. Its index is
/// neither built nor dropped. Without a readable index kind nothing is reported for it.
#[derive(Debug, Clone)]
pub struct Unreadable(pub CatalogEntry, pub Option<IndexKind>, pub String);

/// A generation with the task that replicates into it, which ends with it.
struct Generation(Arc<LiveIndex>, JoinHandle<()>);

impl Generation {
    /// Stops what still builds the generation; its store finishes the job it is doing.
    fn retire(&self) {
        self.0.retired.store(true, Ordering::Relaxed);
        self.1.abort();
    }

    /// True once nothing writes the files of the retired generation any more: its task, which
    /// opens stores, has ended and every store has closed.
    fn is_closed(&self) -> bool {
        self.1.is_finished() && self.0.store_threads.receiver_count() == 0
    }
}

impl Drop for Generation {
    fn drop(&mut self) {
        self.retire();
    }
}

/// What this server has of one index: the generation that answers queries, and the one that is
/// being built to replace it after a definition change.
struct Slot {
    main: Generation,
    staged: Option<Generation>,
}

/// The registry of live indexes.
pub struct Indexes {
    store: Store,
    replicator: Arc<Replicator>,
    /// The materialized views this server writes, when it is their writer.
    views: Option<Views>,
    slots: RwLock<HashMap<ObjectId, Slot>>,
    unreadable: RwLock<Vec<Unreadable>>,
    /// The dropped and replaced generations whose files are still written, which are deleted
    /// once they are closed (`ReplicationIndexManager.drop`: shut down, then drop the index).
    closing: Mutex<Vec<Generation>>,
    journal: Journal,
    /// The builds of the last run, until the catalog was read for the first time.
    last_run: Mutex<Vec<Build>>,
    /// The number of the last build of every index.
    last_numbers: Mutex<HashMap<ObjectId, u32>>,
    /// The last user version of every index. Java keeps the generation in its journal; ours
    /// starts the builds of the last run from their numbers, at attempt 0.
    last_users: Mutex<HashMap<ObjectId, u32>>,
    /// The catalog was applied for the first time.
    started: AtomicBool,
    initialized: AtomicBool,
}

impl Indexes {
    /// `last_run` are the builds to go on with.
    pub fn new(store: Store, replicator: Replicator, views: Option<Views>, journal: Journal, last_run: Vec<Build>) -> Self {
        let (slots, unreadable, closing, started, initialized) = Default::default();
        let mut last_numbers: HashMap<ObjectId, u32> = HashMap::new();
        for build in &last_run {
            last_numbers.entry(build.entry.index_id).and_modify(|last| *last = build.number.max(*last)).or_insert(build.number);
        }
        let last_users = Mutex::new(last_numbers.clone());
        let (replicator, last_run, last_numbers) = (Arc::new(replicator), Mutex::new(last_run), Mutex::new(last_numbers));
        Self { store, replicator, views, slots, unreadable, closing, journal, last_run, last_numbers, last_users, started, initialized }
    }

    /// True once the catalog was read for the first time and every index of it has loaded what was
    /// stored, so that no query sees a part of an index. It stays true from then on.
    pub fn replication_initialized(&self) -> bool {
        let is_loaded = |(main, _): &(Arc<LiveIndex>, _)| main.loaded.load(Ordering::Relaxed);
        if self.started.load(Ordering::Relaxed) && self.generations().iter().all(is_loaded) {
            self.initialized.store(true, Ordering::Relaxed);
        }
        self.initialized.load(Ordering::Relaxed)
    }

    /// Ends the replication of every index and materialized view and waits for it, as
    /// `MongoDbReplicationManager.shutdown` does. Nothing is committed.
    pub async fn shutdown(&self) {
        crate::info!(REPLICATION_MANAGER, "Shutting down.");
        let slots: Vec<Slot> = self.slots.write().unwrap_or_else(PoisonError::into_inner).drain().map(|(_, slot)| slot).collect();
        for mut generation in slots.into_iter().flat_map(|slot| [Some(slot.main), slot.staged]).flatten() {
            generation.retire();
            drop((&mut generation.1).await);
            // A commit in progress is finished (`InitialSyncManager.awaitShutdown`).
            let timeout = if generation.0.embedding.is_some() { EMBEDDING_SHUTDOWN_TIMEOUT } else { SHUTDOWN_TIMEOUT };
            if tokio::time::timeout(timeout, generation.0.store_threads.closed()).await.is_err() {
                crate::log::crash("timed out waiting to shut down", "an index store is still busy");
            }
        }
        if let Some(views) = &self.views {
            views.stop().await;
        }
    }

    /// The serving generation of every index, with its staged generation.
    pub fn generations(&self) -> Vec<(Arc<LiveIndex>, Option<Arc<LiveIndex>>)> {
        let staged = |slot: &Slot| slot.staged.as_ref().map(|staged| staged.0.clone());
        let slots = self.slots.read();
        slots.iter().flat_map(|slots| slots.values()).map(|s| (s.main.0.clone(), staged(s))).collect()
    }

    /// Every generation of every index.
    pub fn all(&self) -> Vec<Arc<LiveIndex>> {
        self.generations().into_iter().flat_map(|(main, staged)| [Some(main), staged]).flatten().collect()
    }

    /// Brings the meters of every index up to date from now on, and watches how far it is behind.
    pub fn report(self: &Arc<Self>) -> JoinHandle<()> {
        let (measured, watched, counted) = (self.clone(), self.clone(), self.clone());
        before_reading(MEASURE_PERIOD, move || {
            measured.all().iter().for_each(|index| index.measure(measured.replicator.stored_bytes(index)));
            let generations = measured.generations();
            let staged = generations.iter().filter(|(_, staged)| staged.is_some()).count();
            config::set(generations.len(), staged, measured.replication_initialized());
        });
        tokio::spawn(async move { counted.replicator.watch_collection_counts(|| counted.all()).await });
        tokio::spawn(async move { watched.replicator.watch_optime(|| watched.all()).await })
    }

    /// The generation of every index that answers queries.
    pub fn serving(&self) -> Vec<Arc<LiveIndex>> {
        self.generations().into_iter().map(|(main, _)| main).collect()
    }

    pub fn unreadable(&self) -> Vec<Unreadable> {
        self.unreadable.read().map(|unreadable| unreadable.clone()).unwrap_or_default()
    }

    /// The generation that answers queries for the index `name` on the collection.
    pub fn find(&self, collection_uuid: bson::Uuid, name: &str) -> Option<Arc<LiveIndex>> {
        let mut serving = self.serving().into_iter();
        let is_it = |key: &crate::model::IndexKey| key.collection_uuid == collection_uuid && key.index_name == name;
        serving.find(|index| is_it(&index.entry.key))
    }

    /// Makes the live indexes follow the catalog: starts new indexes, stages a generation for a
    /// changed definition, swaps in staged generations that are ready, and drops indexes that are
    /// neither in `desired` nor in `unreadable`.
    fn apply(&self, desired: Vec<(CatalogEntry, StoredDefinition)>, unreadable: Vec<Unreadable>) {
        let (Ok(mut slots), Ok(mut current)) = (self.slots.write(), self.unreadable.write()) else {
            return;
        };
        let readable = desired.iter().map(|(entry, _)| entry.index_id);
        let kept: Vec<ObjectId> = readable.chain(unreadable.iter().map(|u| u.0.index_id)).collect();
        self.restore(&mut slots, &kept);
        plan::log(&slots, &desired, &kept);
        let mut retired: Vec<Generation> =
            slots.extract_if(|id, _| !kept.contains(id)).flat_map(|(_, slot)| [Some(slot.main), slot.staged]).flatten().collect();
        for (entry, stored) in desired {
            let id = entry.index_id;
            let same_as = |generation: &Generation| !differ(&generation.0.stored, &stored);
            match slots.get_mut(&id) {
                None => {
                    let main = self.start(entry, stored, self.next_number(id), self.next_user(id));
                    slots.insert(id, Slot { main, staged: None });
                }
                Some(slot) if slot.staged.as_ref().is_some_and(same_as) => {}
                Some(slot) if same_as(&slot.main) => {
                    // `IndexRecoveryStager`: an index that cannot go on is built again next to it.
                    let recovers = slot.main.0.status() == Status::RecoveringNonTransient;
                    let model::Generation { user_version, attempt } = slot.main.0.generation;
                    let again = model::Generation { user_version, attempt: attempt + 1 };
                    retired.extend(std::mem::replace(
                        &mut slot.staged,
                        recovers.then(|| self.start(entry, stored, self.next_number(id), again)),
                    ));
                }
                Some(slot) => retired.extend(slot.staged.replace(self.start(entry, stored, self.next_number(id), self.next_user(id)))),
            }
        }
        for slot in slots.values_mut() {
            // The staged generation takes over once it can answer queries, or at once when the
            // main one cannot and never will without a rebuild (`StagedIndexesSwapper`).
            let main = slot.main.0.status();
            let kept = main.can_service_queries() || matches!(main, Status::Unknown | Status::DoesNotExist);
            let ready = |staged: &mut Generation| !kept || staged.0.status().can_service_queries();
            if let Some(staged) = slot.staged.take_if(ready) {
                retired.push(std::mem::replace(&mut slot.main, staged));
            }
        }
        let build = |role, generation: &Generation| Build { role, number: generation.0.number, entry: generation.0.entry.clone() };
        let of_slot = |slot: &Slot| {
            let staged = slot.staged.as_ref().map(|staged| (build(Role::Staged, staged), staged.0.clone()));
            std::iter::once((build(Role::Live, &slot.main), slot.main.0.clone())).chain(staged)
        };
        let (mut builds, live): (Vec<Build>, Vec<Arc<LiveIndex>>) = slots.values().flat_map(of_slot).unzip();
        builds.sort_by_key(|build| (build.entry.index_id, build.number));
        let unread: Vec<ObjectId> = unreadable.iter().map(|unreadable| unreadable.0.index_id).collect();
        // Queries need not wait for the disk.
        drop(slots);
        *current = unreadable;
        drop(current);
        let mut closing = self.closing.lock().unwrap_or_else(PoisonError::into_inner);
        retired.iter().for_each(Generation::retire);
        closing.extend(retired);
        closing.retain(|generation| !generation.is_closed());
        let written: Vec<Arc<LiveIndex>> = live.iter().cloned().chain(closing.iter().map(|generation| generation.0.clone())).collect();
        drop(closing);
        // A store is only deleted once no restart would look for it, and nothing writes it.
        match self.journal.record(&builds) {
            Ok(()) => self.replicator.sweep(&written, &unread),
            Err(e) => crate::warn!(CONFIG_MANAGER, "failed to write config journal", "stack_trace" => e.to_string()),
        }
        if let Some(views) = &self.views {
            views.retain(&live);
        }
        self.started.store(true, Ordering::Relaxed);
    }

    /// Goes on with the builds of the last run, each with the definition it was made from, so that
    /// an index answers queries while a changed definition is built (`ConfigInitializer`).
    fn restore(&self, slots: &mut HashMap<ObjectId, Slot>, kept: &[ObjectId]) {
        let mut builds = std::mem::take(&mut *self.last_run.lock().unwrap_or_else(PoisonError::into_inner));
        builds.sort_by_key(|build| build.role == Role::Staged);
        for Build { number, entry, .. } in builds {
            let id = entry.index_id;
            let Some(stored) = StoredDefinition::parse(&entry.definition, UnknownFields::Reject).ok().filter(|_| kept.contains(&id)) else {
                continue;
            };
            let generation = self.start(entry, stored, number, model::Generation { user_version: number, attempt: 0 });
            match slots.get_mut(&id) {
                Some(slot) => slot.staged = Some(generation),
                None => drop(slots.insert(id, Slot { main: generation, staged: None })),
            }
        }
    }

    /// The number of a new build of an index. No number is given twice, because the store of a
    /// dropped build may be open, or still being created, for a while.
    fn next_number(&self, index: ObjectId) -> u32 {
        let mut last = self.last_numbers.lock().unwrap_or_else(PoisonError::into_inner);
        *last.entry(index).and_modify(|number| *number += 1).or_insert(0)
    }

    /// The generation of a new build that is no rebuild after a failure (`ConfigState.getNewUserIndexVersion`).
    fn next_user(&self, index: ObjectId) -> model::Generation {
        let mut last = self.last_users.lock().unwrap_or_else(PoisonError::into_inner);
        let user_version = *last.entry(index).and_modify(|user| *user += 1).or_insert(0);
        model::Generation { user_version, attempt: 0 }
    }

    fn start(&self, entry: CatalogEntry, stored: StoredDefinition, number: u32, generation: model::Generation) -> Generation {
        let index = Arc::new(LiveIndex::new(entry, stored, number, generation));
        let problem = index.searcher().problem.clone();
        if let Some(problem) = problem {
            index.set_status(Status::Failed, Some(format!("Initialization failed: {problem}")));
            index.loaded.store(true, Ordering::Relaxed);
            return Generation(index, tokio::spawn(std::future::ready(())));
        }
        let Some(embedded) = &index.embedding else {
            let (replicator, opened) = (self.replicator.clone(), index.clone());
            let replication = async move {
                if let Some(target) = replicator.open(&opened).await {
                    replicator.run(target, None).await;
                }
            };
            return Generation(index, panics::spawn(REPLICATION_FAILED, replication));
        };
        // An auto-embedding index is built from its materialized view, once that has caught up.
        let written = self.views.as_ref().map(|views| views.write(&index, embedded));
        let name = view::name(index.entry.index_id, embedded);
        let task =
            panics::spawn(REPLICATION_FAILED, follow_view(self.store.clone(), self.replicator.clone(), index.clone(), name, written));
        Generation(index, task)
    }
}

/// True when the catalog asks for another generation than the one built from `mine`.
fn differ(mine: &StoredDefinition, desired: &StoredDefinition) -> bool {
    let (ours, theirs) = (&mine.identity, &desired.identity);
    !mine.definition.is_equivalent(&desired.definition) || ours.definition_version != theirs.definition_version || ours.view != theirs.view
}

/// Replicates an auto-embedding index from its materialized view `name`. `written` is the status
/// of the view when this server writes it.
async fn follow_view(
    store: Store,
    replicator: Arc<Replicator>,
    index: Arc<LiveIndex>,
    name: String,
    written: Option<watch::Receiver<Detail<Status>>>,
) {
    let Some(target) = replicator.open(&index).await else {
        return;
    };
    // An index that was built before a restart goes on from the view as it is.
    let is_built = matches!(target.store.committed_position().await, Some(Position::Steady(..)));
    let mut written = written.filter(|_| !is_built);
    if let Some(view) = &mut written {
        loop {
            let Detail { status_code, message, .. } = view.borrow_and_update().clone();
            if status_code == Status::Steady {
                break;
            }
            index.set_status(status_code, message);
            if view.changed().await.is_err() {
                return;
            }
        }
    }
    let uuid = loop {
        let views = store.collections(DATABASE).await.unwrap_or_default();
        let uuid = views.iter().find(|view| view.name == name).and_then(|view| view.info.uuid.as_ref()?.to_uuid().ok());
        match uuid {
            Some(uuid) => {
                index.set_view_resolution(&name, Ok(()));
                break uuid;
            }
            None => tokio::time::sleep(VIEW_WAIT).await,
        }
    };
    let source = Source::materialized_view(&index.entry, &name, uuid);
    replicator.run(target, Some(source)).await;
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use bson::{Document, doc};

    use super::*;
    use crate::live::Change;
    use crate::model::IndexKey;
    use crate::replication::{Settings, SyncSource, Target, until_closed};

    /// An index over a view that keeps the documents from `year` on.
    fn desired(index_id: ObjectId, year: i32) -> (CatalogEntry, StoredDefinition) {
        let collection_uuid = bson::Uuid::new();
        let pipeline = [doc! {"$match": {"$expr": {"$gte": ["$year", year]}}}];
        let definition = doc! {
            "indexID": index_id, "name": "default", "database": "test", "lastObservedCollectionName": "movies",
            "collectionUUID": collection_uuid, "view": {"name": "v", "exists": true, "effectivePipeline": pipeline},
            "mappings": {"dynamic": true}, "definitionVersion": 0_i64, "definitionVersionCreatedAt": "2024-01-02T03:04:05Z",
        };
        let stored = StoredDefinition::parse(&definition, UnknownFields::Reject).unwrap();
        let key = IndexKey { collection_uuid, index_name: "default".into() };
        (CatalogEntry { key, index_id, definition, customer_definition: None, schema_version: 1 }, stored)
    }

    /// The indexes of a server that has no mongod, so that nothing is ever scanned.
    fn server(data: &Path) -> Indexes {
        let options = mongodb::options::ClientOptions::builder().hosts(Vec::new()).build();
        let store = Store::new(&mongodb::Client::with_options(options).unwrap());
        let last_run = crate::journal::read(data).unwrap().builds;
        Indexes::new(store, Replicator::new(SyncSource::none(), Settings::of_tests(), data), None, Journal::new(data), last_run)
    }

    fn data_directory(name: &str) -> crate::scratch::Scratch {
        let path = crate::scratch::Scratch::new(&format!("indexes-{name}"));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn files(data: &Path) -> Vec<String> {
        let files = std::fs::read_dir(data.join("indexes")).into_iter().flatten().flatten();
        files.map(|file| file.file_name().into_string().unwrap()).collect()
    }

    fn all(indexes: &Indexes) -> Vec<Arc<LiveIndex>> {
        indexes.generations().into_iter().flat_map(|(main, staged)| std::iter::once(main).chain(staged)).collect()
    }

    async fn until_loaded(indexes: &Indexes) {
        while !all(indexes).iter().all(|index| index.loaded.load(Ordering::Relaxed)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Numbers that look random but are the same in every run.
    fn random(state: &mut u64) -> u64 {
        *state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        *state >> 33
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn indexes_that_come_go_and_change_never_lose_a_store_to_the_cleanup() {
        let data = data_directory("stress");
        let indexes = server(&data);
        let ids: Vec<ObjectId> = (0..40).map(|_| ObjectId::new()).collect();
        let mut state = 7;
        for _ in 0..100 {
            // Most indexes are in the catalog, with one of three definitions.
            let wanted = ids.iter().filter_map(|id| {
                let (is_there, year) = (random(&mut state) % 10 < 7, random(&mut state) % 3);
                is_there.then(|| desired(*id, i32::try_from(year).unwrap()))
            });
            let wanted: Vec<_> = wanted.collect();
            tokio::task::block_in_place(|| indexes.apply(wanted, Vec::new()));
            let failed: Vec<_> = all(&indexes).iter().map(|index| index.detail()).filter(|d| d.status_code == Status::Failed).collect();
            assert!(failed.is_empty(), "{failed:?}");
        }
        until_loaded(&indexes).await;
        assert!(all(&indexes).iter().all(|index| index.status() != Status::Failed));
        // What dropped builds still created is gone with the next cleanups, and nothing else is.
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let serving = indexes.generations().into_iter().map(|(main, staged)| staged.unwrap_or(main));
            let wanted = serving.map(|index| (index.entry.clone(), index.stored.clone())).collect();
            tokio::task::block_in_place(|| indexes.apply(wanted, Vec::new()));
            if files(&data).len() == all(&indexes).len() {
                break;
            }
        }
        assert_eq!(files(&data).len(), all(&indexes).len());
    }

    /// Stores one document for the index, as replication does.
    async fn fill(data: &Path, (entry, stored): (CatalogEntry, StoredDefinition), number: u32, document: Document) {
        let replicator = Replicator::new(SyncSource::none(), Settings::of_tests(), data);
        let index = Arc::new(LiveIndex::new(entry, stored, number, Default::default()));
        let mut target = replicator.open(&index).await.unwrap();
        target.apply(vec![Change::Upsert(document)], Position::Dropped).await.unwrap();
        target.store.commit("test").await.unwrap();
        drop(target);
        closed(data).await;
    }

    fn documents(index: &LiveIndex) -> u64 {
        index.engine.read().unwrap().num_docs()
    }

    /// The number of every build with its documents, the serving one first.
    fn builds(indexes: &Indexes) -> Vec<(u32, u64)> {
        all(indexes).iter().map(|index| (index.number, documents(index))).collect()
    }

    /// What the catalog says, once, with everything loaded.
    async fn apply(indexes: &Indexes, wanted: &(CatalogEntry, StoredDefinition)) {
        indexes.apply(vec![wanted.clone()], Vec::new());
        until_loaded(indexes).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shutdown_ends_the_replication_of_every_index() {
        let data = data_directory("shutdown");
        let indexes = server(&data);
        apply(&indexes, &desired(ObjectId::new(), 2000)).await;
        let replicated = all(&indexes);
        indexes.shutdown().await;
        assert!(all(&indexes).is_empty());
        // Only this test still holds the index: the task that replicated into it is gone.
        assert!(replicated.iter().all(|index| Arc::strong_count(index) == 1));
        assert!(replicated.iter().all(|index| index.store_threads.receiver_count() == 0));
    }

    /// Applies `wanted` until only the stores of the generations in use are left, as the catalog
    /// polls do while the stores of dropped generations close.
    async fn until_swept(indexes: &Indexes, wanted: &[(CatalogEntry, StoredDefinition)], data: &Path) {
        let swept = async {
            while files(data).len() > all(indexes).len() {
                tokio::time::sleep(Duration::from_millis(5)).await;
                indexes.apply(wanted.to_vec(), Vec::new());
            }
        };
        tokio::time::timeout(Duration::from_secs(60), swept).await.unwrap();
    }

    /// Ends the server as a crash does: nothing more is written.
    async fn stop(indexes: Indexes, data: &Path) {
        drop(indexes);
        closed(data).await;
    }

    async fn closed(data: &Path) {
        for file in files(data) {
            until_closed(&data.join("indexes").join(file)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opening_an_index_is_timed_and_a_failure_counted() {
        use crate::metrics::config::LIFECYCLE;
        let data = data_directory("lifecycle");
        let replicator = Replicator::new(SyncSource::none(), Settings::of_tests(), &data);
        let (entry, stored) = desired(ObjectId::new(), 2000);
        let [good, bad] = [0, 1].map(|number| Arc::new(LiveIndex::new(entry.clone(), stored.clone(), number, Default::default())));
        std::fs::create_dir_all(replicator.store_path(&bad)).unwrap();
        let (timed, failed) = (LIFECYCLE.initialized.count(), LIFECYCLE.failed_initializations.get());
        assert!(replicator.open(&good).await.is_some() && replicator.open(&bad).await.is_none());
        assert!(LIFECYCLE.initialized.count() >= timed + 2 && LIFECYCLE.failed_initializations.get() > failed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_index_serves_its_old_definition_until_the_new_one_is_built_also_after_restarts() {
        let data = data_directory("update");
        let id = ObjectId::new();
        let [first, second, third] = [2000, 2010, 2020].map(|year| desired(id, year));
        fill(&data, first.clone(), 0, doc! {"_id": 1, "year": 2005}).await;
        assert!(files(&data).contains(&format!("{}.0.segments", id.to_hex())));
        let indexes = server(&data);
        apply(&indexes, &first).await;
        all(&indexes)[0].set_status(Status::Steady, None);
        // The update: the new build starts next to the old one.
        apply(&indexes, &second).await;
        assert_eq!(builds(&indexes), [(0, 1), (1, 0)]);
        stop(indexes, &data).await;
        // A restart during the build goes on with both.
        let indexes = server(&data);
        apply(&indexes, &second).await;
        assert_eq!(builds(&indexes), [(0, 1), (1, 0)]);
        assert_eq!(all(&indexes)[0].entry, first.0);
        all(&indexes)[0].set_status(Status::Steady, None);
        // Another update replaces the build that is not ready.
        apply(&indexes, &third).await;
        assert_eq!(builds(&indexes), [(0, 1), (2, 0)]);
        stop(indexes, &data).await;
        // The update is taken back while the server is down.
        let indexes = server(&data);
        apply(&indexes, &first).await;
        assert_eq!(builds(&indexes), [(0, 1)]);
        all(&indexes)[0].set_status(Status::Steady, None);
        // A number is not used again, and a build that is ready takes over for good.
        apply(&indexes, &second).await;
        assert_eq!(builds(&indexes), [(0, 1), (3, 0)]);
        all(&indexes)[1].set_status(Status::Steady, None);
        apply(&indexes, &second).await;
        until_swept(&indexes, std::slice::from_ref(&second), &data).await;
        assert_eq!((builds(&indexes), files(&data)), (vec![(3, 0)], vec![format!("{}.3.redb", id.to_hex())]));
        stop(indexes, &data).await;
        let indexes = server(&data);
        apply(&indexes, &second).await;
        assert_eq!(builds(&indexes), [(3, 0)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_index_that_was_dropped_while_the_server_was_down_is_gone() {
        let data = data_directory("dropped");
        let dropped = desired(ObjectId::new(), 2000);
        let indexes = server(&data);
        apply(&indexes, &dropped).await;
        assert_eq!(files(&data).len(), 1);
        stop(indexes, &data).await;
        let indexes = server(&data);
        indexes.apply(Vec::new(), Vec::new());
        assert!(all(&indexes).is_empty() && files(&data).is_empty());
        assert!(crate::journal::read(&data).unwrap().builds.is_empty());
    }

    /// The files of a dropped index stay while its store may still commit into them, and are
    /// deleted once it has closed them (`ReplicationIndexManager.drop`: shut down, then drop the
    /// index). The aborted replication cannot end while this single thread applies.
    #[tokio::test]
    async fn a_dropped_index_is_deleted_only_once_its_store_has_closed() {
        let data = data_directory("drop-while-open");
        let indexes = server(&data);
        apply(&indexes, &desired(ObjectId::new(), 2000)).await;
        let stored = files(&data);
        indexes.apply(Vec::new(), Vec::new());
        assert_eq!(files(&data), stored);
        until_swept(&indexes, &[], &data).await;
        assert!(files(&data).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_after_a_failure_is_the_next_attempt_and_a_change_the_next_user_version() {
        let data = data_directory("generations");
        let indexes = server(&data);
        let id = ObjectId::new();
        let staged =
            |indexes: &Indexes| indexes.generations().first().and_then(|(_, staged)| staged.as_ref().map(|staged| staged.generation));
        let at = |user_version, attempt| Some(model::Generation { user_version, attempt });
        let first = desired(id, 2000);
        tokio::task::block_in_place(|| indexes.apply(vec![first.clone()], Vec::new()));
        let main = indexes.generations().first().map(|(main, _)| main.clone()).unwrap();
        assert_eq!(Some(main.generation), at(0, 0));
        main.set_recovering(None);
        tokio::task::block_in_place(|| indexes.apply(vec![first], Vec::new()));
        assert_eq!(staged(&indexes), at(0, 1));
        tokio::task::block_in_place(|| indexes.apply(vec![desired(id, 2001)], Vec::new()));
        assert_eq!(staged(&indexes), at(1, 0));
    }
}
