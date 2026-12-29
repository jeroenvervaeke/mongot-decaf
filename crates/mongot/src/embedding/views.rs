//! The materialized views this server writes: at most one writer per view, whatever generations
//! of the index read it (`MaterializedViewManager`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bson::Document;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

use super::view;
use super::writer::{InitialSync, Reports, ViewAccess, ViewWriter};
use crate::definition::AutoEmbedding;
use crate::live::LiveIndex;
use crate::metrics::view::ViewMeters;
use crate::model::{CatalogEntry, Detail, Status};
use crate::panics;
use crate::replication::{Replicator, Source};

const LOGGER: &str = "com.xgen.mongot.replication.mongodb.autoembedding.MaterializedViewManager";

/// The writers by the name of their view.
pub struct Views {
    access: Arc<ViewAccess>,
    replicator: Arc<Replicator>,
    writers: Mutex<HashMap<String, Writer>>,
}

struct Writer {
    entry: CatalogEntry,
    definition: AutoEmbedding,
    /// Shared with the writer that replaces this one for the same generation of the view.
    meters: Arc<ViewMeters>,
    task: JoinHandle<()>,
    /// The requests that `task` sent and that mongod may still run when the task is gone.
    requests: TaskTracker,
}

impl Writer {
    /// Ends the writer. Afterwards mongod runs no request of it any more: a late one would create
    /// a dropped view again, or put an old document in the view of the next writer.
    async fn stop(mut self) {
        self.task.abort();
        (&mut self.task).await.ok();
        self.requests.close();
        self.requests.wait().await;
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Views {
    pub fn new(access: ViewAccess, replicator: Replicator) -> Self {
        Self { access: Arc::new(access), replicator: Arc::new(replicator), writers: Mutex::default() }
    }

    /// Writes the view of the generation `index` from now on, in place of the generation before
    /// it. Returns the status of the view.
    pub fn write(&self, index: &Arc<LiveIndex>, definition: &AutoEmbedding) -> watch::Receiver<Detail<Status>> {
        let entry = &index.entry;
        let name = view::name(entry.index_id, definition);
        let mut writers = self.writers();
        let replaced = writers.remove(&name);
        let index_id = entry.index_id.to_hex();
        let meters = match &replaced {
            Some(old) if old.meters.is_of(&index_id, index.generation.user_version) => old.meters.clone(),
            _ => Arc::new(ViewMeters::new(&index_id, index.generation.user_version, &name, index.kind)),
        };
        meters.set_leader(true);
        let initial_sync = match &replaced {
            Some(old) => {
                let initial_sync =
                    if view_stays((&old.entry, &old.definition), (entry, definition)) { InitialSync::Skip } else { InitialSync::Run };
                crate::info!(LOGGER, "Replacing existing generator for generation", "collectionName" => &name);
                crate::info!(LOGGER, "Determined index action when replacing existing generator for generation", "skipInitialSync" => initial_sync == InitialSync::Skip);
                initial_sync
            }
            None => InitialSync::Run,
        };
        let (status, receiver) = watch::channel(Detail::new(Status::NotStarted, None));
        let (access, replicator, entry, embedded) = (self.access.clone(), self.replicator.clone(), entry.clone(), definition.clone());
        let embedded_definition = definition.clone();
        let (written, requests, resolved) = (entry.clone(), TaskTracker::new(), Arc::downgrade(index));
        let lease = name.clone();
        let resolution = Box::new(move |result: Result<(), &'static str>| {
            resolved.upgrade().into_iter().for_each(|index| index.set_view_resolution(&lease, result));
        });
        let reports = Reports { status, meters: meters.clone(), resolution };
        let tracker = requests.clone();
        // Also waited for when this writer is itself replaced before that.
        let stopped = replaced.map(|replaced| requests.spawn(replaced.stop()));
        let task = panics::spawn("failed to replicate a materialized view", async move {
            if let Some(stopped) = stopped {
                stopped.await.ok();
            }
            let writer = ViewWriter::open(access, tracker, embedded, &entry, initial_sync, reports).await;
            let source = Source::new(&entry, &[]).with_partial_updates(embedded_definition);
            replicator.run_in_id_order(source, writer).await;
        });
        writers.insert(name, Writer { entry: written, definition: definition.clone(), meters, task, requests });
        receiver
    }

    /// Stops every writer, and waits until mongod runs no request of them.
    pub async fn stop(&self) {
        let writers: Vec<Writer> = self.writers().drain().map(|(_, writer)| writer).collect();
        futures::future::join_all(writers.into_iter().map(Writer::stop)).await;
    }

    /// Stops the writers of views that no index generation in `live` reads, and drops the views
    /// of deleted indexes. The view of an older definition stays for the stale-lease cleanup.
    pub fn retain(&self, live: &[Arc<LiveIndex>]) {
        let name = |index: &Arc<LiveIndex>| Some(view::name(index.entry.index_id, index.embedding.as_ref()?));
        let names: Vec<String> = live.iter().filter_map(name).collect();
        for (name, writer) in self.writers().extract_if(|name, _| !names.contains(name)) {
            let is_deleted = !live.iter().any(|index| index.entry.index_id == writer.entry.index_id);
            let access = self.access.clone();
            tokio::spawn(async move {
                writer.stop().await;
                if !is_deleted {
                    return;
                }
                crate::info!(LOGGER, "Index deleted; dropping its materialized view collections and leases", "collectionName" => &name);
                if let Err(e) = access.drop_view(&name).await {
                    crate::warn!(LOGGER, "Failed to drop the deleted index's materialized view collection; leaving its lease for the stale-lease GC", "error" => e.to_string());
                }
            });
        }
    }

    fn writers(&self) -> MutexGuard<'_, HashMap<String, Writer>> {
        self.writers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether the view needs no new scan for another definition of its index
/// (`MaterializedViewIndexGenerationUtil.skipInitialSync`). An update that changes nothing asks
/// for one: it is how an operator repairs a view.
fn view_stays(old: (&CatalogEntry, &AutoEmbedding), new: (&CatalogEntry, &AutoEmbedding)) -> bool {
    let without_version = |entry: &CatalogEntry| {
        entry.definition.clone().into_iter().filter(|(key, _)| !key.starts_with("definitionVersion")).collect::<Document>()
    };
    let is_same = |key: &str| old.0.definition.get(key) == new.0.definition.get(key);
    let has_changes = match new.0.definition.get_str("type") {
        Ok("vectorSearch") => !["fields", "numPartitions", "indexFeatureVersion"].into_iter().all(is_same),
        _ if !is_same("view") => return false,
        _ => without_version(old.0) != without_version(new.0),
    };
    new.1.holds_the_same(old.1) && (is_same("definitionVersion") || has_changes)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bson::{doc, oid::ObjectId};
    use rstest::rstest;

    use super::*;
    use crate::model::IndexKey;

    fn entry(definition: Document) -> CatalogEntry {
        let key = IndexKey { collection_uuid: bson::Uuid::from_bytes([1; 16]), index_name: "ae".into() };
        CatalogEntry { key, index_id: ObjectId::from_bytes([1; 12]), schema_version: 1, definition, customer_definition: None }
    }

    #[rstest]
    #[case::the_same_again(doc! {"definitionVersion": 1_i64}, [false, false])]
    #[case::of_the_same_version(doc! {}, [true, true])]
    #[case::another_view(doc! {"definitionVersion": 1_i64, "view": {"name": "v"}}, [false, false])]
    #[case::another_view_of_the_same_version(doc! {"view": {"name": "v"}}, [true, false])]
    #[case::more_partitions(doc! {"definitionVersion": 1_i64, "numPartitions": 2}, [true, true])]
    #[case::more_partitions_and_another_view(doc! {"definitionVersion": 1_i64, "numPartitions": 2, "view": {"name": "v"}}, [true, false])]
    fn a_view_stays_when_only_the_index_over_it_changes(#[case] change: Document, #[case] expected: [bool; 2]) {
        let stays = ["vectorSearch", "search"].map(|kind| {
            let old = doc! {"type": kind, "definitionVersion": 0_i64, "fields": []};
            let mut new = old.clone();
            new.extend(change.clone());
            view_stays((&entry(old), &AutoEmbedding::default()), (&entry(new), &AutoEmbedding::default()))
        });
        assert_eq!(stays, expected);
    }

    #[tokio::test]
    async fn a_stopped_writer_has_no_request_left() {
        let (requests, done) = (TaskTracker::new(), Arc::new(Mutex::new(false)));
        let (tracker, is_done) = (requests.clone(), done.clone());
        let task = tokio::spawn(async move {
            let request = async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                *is_done.lock().unwrap() = true;
            };
            tracker.spawn(request).await.ok();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let definition = AutoEmbedding::default();
        let meters = Arc::new(ViewMeters::new("6b41", 0, "6b41-abc-1-0", "vector_search_auto_embedding"));
        Writer { entry: entry(doc! {}), definition, meters, task, requests }.stop().await;
        assert!(*done.lock().unwrap());
    }
}
