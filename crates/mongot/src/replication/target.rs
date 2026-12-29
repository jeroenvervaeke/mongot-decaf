//! What replication writes a collection to. An index is one; a materialized view is another.

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Instant;

use bson::{Bson, Document, Timestamp};
use sha2::{Digest, Sha256};
use tokio::task::block_in_place;

use super::durable::{Position, ScanPosition, Store};
use super::limits::Wait;
use super::mongod::{Failure, Mongod};
use super::{MANAGER, token_time};
use crate::embedding::Embedder;
use crate::engine::{self, Analyzed, Engine};
use crate::live::{Change, LiveIndex};
use crate::metrics::embedding::Workload;
use crate::metrics::index::INDEXES;
use crate::metrics::progress::{Progress, StreamMeters};
use crate::model::Status;
use crate::models;
use crate::stop::{self, Stop};

/// What follows a steady state that can only go on from a new scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rebuild {
    /// The target scans its collection again.
    InPlace,
    /// Replication ends: the target serves what it has while another one is built.
    Elsewhere,
}

pub trait Target: Send {
    /// The position of the last commit. The reference also resumes from there, not from what it
    /// wrote since.
    fn position(&self) -> impl Future<Output = Option<Position>> + Send;

    fn set_status(&mut self, status: Status, message: Option<String>) -> impl Future<Output = ()> + Send;

    /// The type of the index in the tag `indexType` of the meters.
    fn index_type(&self) -> &'static str;

    /// Writes the changes, which lead to `position`. They are of different documents. Gives the
    /// number of bytes written.
    fn apply(&mut self, changes: Vec<Change>, position: Position) -> impl Future<Output = Result<u64, Failure>> + Send;

    /// Told when a scan cursor opens on `sync`, reading the collection after `read_after`. Its
    /// first batch starts with the last document scanned.
    fn scan_opened(&mut self, _sync: &Mongod, _read_after: Timestamp) {}

    /// Told before the last batch of a scan cursor is written.
    fn scan_exhausted(&mut self) {}

    /// Told when a scan up to `scan` has read the whole collection.
    fn scan_finished(&mut self, scan: &ScanPosition) -> impl Future<Output = Result<(), Failure>> + Send;

    /// Makes everything written so far, and `position`, survive a restart. A target may do that
    /// in the background; a restart before it is done goes on from the commit before.
    fn commit(&mut self, position: Position) -> impl Future<Output = Result<(), Failure>> + Send;

    /// Prepares for a scan from the start, or ends with `position`.
    fn clear(&mut self, position: Option<Position>) -> impl Future<Output = ()> + Send;

    /// Told when the initial sync or the steady state, `during` which it was, fails.
    fn failed(&self, _during: Status) {}

    /// The meters of the index or view about the change stream it reads.
    fn stream_meters(&self) -> Option<StreamMeters> {
        None
    }

    /// Told when the change stream cannot be continued for `reason`.
    fn rebuild(&mut self, reason: &str) -> impl Future<Output = Rebuild> + Send;
}

/// An index in memory, saved in a store on disk.
pub struct IndexTarget {
    pub index: Arc<LiveIndex>,
    pub store: Store,
    field_limit: Option<usize>,
    pub embedder: Option<Arc<Embedder>>,
}

impl IndexTarget {
    /// Opens the store at `path` and replaces the index by the saved one. A store that cannot be
    /// read is deleted, and the index is built again from mongod, as the reference does with an
    /// index directory it cannot read. One that is in use is left alone.
    pub async fn open(path: &Path, index: Arc<LiveIndex>, field_limit: Option<usize>) -> anyhow::Result<Self> {
        let store = match load(path, &index).await {
            Ok(store) => store,
            Err(e) if matches!(e.downcast_ref(), Some(redb::DatabaseError::DatabaseAlreadyOpen)) => return Err(e),
            Err(e) => {
                crate::warn!(MANAGER, "The stored index cannot be read, building it again", "path" => path.display().to_string(), "error" => format!("{e:#}"));
                std::fs::remove_file(path)?;
                drop(std::fs::remove_dir_all(path.with_extension("segments")));
                load(path, &index).await?
            }
        };
        Ok(Self { index, store, field_limit, embedder: None })
    }
}

impl IndexTarget {
    /// Embeds the `text` fields of the changed documents (`EmbeddingIndexingWorkScheduler`). A
    /// model that is not known fails an index that is being built, also when nothing changed. One
    /// that was built before goes on with what it has while another one is tried.
    async fn embed(&self, changes: &mut [Change], position: &Position) -> Result<(), Failure> {
        let failed = |e| {
            let problem = format!("com.xgen.mongot.embedding.exceptions.EmbeddingProviderNonTransientException: {e}");
            if matches!(position, Position::Steady(..)) { Failure::Rejected(problem) } else { Failure::Unexpected(problem) }
        };
        if self.index.texts.is_empty() {
            return Ok(());
        }
        for field in &self.index.texts {
            models::get(&field.model).map_err(failed)?;
        }
        let embedder = self.embedder.as_ref().ok_or_else(|| failed("Embedding service not initialized.".to_owned()))?;
        let upserted = changes.iter_mut().filter_map(|change| match change {
            Change::Upsert(document) | Change::Partial(document, _) => Some(document),
            Change::Delete(_) => None,
        });
        let workload = if matches!(position, Position::Steady(..)) { Workload::ChangeStream } else { Workload::CollectionScan };
        embedder.embed_into(&self.index.texts, &mut upserted.collect::<Vec<_>>(), workload).await.map_err(|e| match e {
            Failure::Rejected(too_large) => failed(too_large),
            transient => transient,
        })
    }
}

impl Target for IndexTarget {
    async fn position(&self) -> Option<Position> {
        let _wait = Wait::on("the index store");
        self.store.committed_position().await
    }

    async fn set_status(&mut self, status: Status, message: Option<String>) {
        self.index.set_status(status, message);
    }

    fn index_type(&self) -> &'static str {
        self.index.kind
    }

    async fn apply(&mut self, mut changes: Vec<Change>, position: Position) -> Result<u64, Failure> {
        let _wait = Wait::on("the index to take changes in");
        crate::memory::wait_until_open(&self.index.entry.index_id.to_hex()).await;
        self.embed(&mut changes, &position).await?;
        let (meters, started) = (&self.index.meters, Instant::now());
        let first = first_id(&changes).cloned();
        let (deletes, updates) = count(&self.index.engine, &changes, &position);
        let total = changes.len();
        let stop = Stop::new(self.index.retired.clone(), None);
        let bytes = block_in_place(|| stop::within(stop, || index(&self.index.engine, &changes, self.field_limit)));
        // Nothing of a retired index is kept, and its task ends.
        let bytes = whole(bytes.map_err(|_retired| Failure::ShutDown)??);
        meters.deletes.add(whole(deletes));
        meters.updates.add(whole(updates));
        meters.inserts.add(whole(total - deletes - updates));
        meters.bytes.add(bytes);
        // Java's refresh after a commit only shows a new reader when documents changed.
        if let Some(time) = record(&meters.progress, started, first.as_ref(), &position).filter(|_| total > 0) {
            meters.set_visible(time);
        }
        // Nothing else changes the documents of the index, so this is the index after the changes.
        let changed = self.index.engine.read().unwrap_or_else(PoisonError::into_inner).snapshot();
        self.index.clone().compact();
        self.store.apply(position, Some(changed));
        Ok(bytes)
    }

    /// The graph of a large vector field is built before the index is ready, as Lucene builds it
    /// while it indexes.
    async fn scan_finished(&mut self, _scan: &ScanPosition) -> Result<(), Failure> {
        block_in_place(|| self.index.finish_compaction());
        Ok(())
    }

    fn failed(&self, during: Status) {
        self.index.meters.progress.failed(during);
    }

    fn stream_meters(&self) -> Option<StreamMeters> {
        Some(self.index.meters.progress.stream.clone())
    }

    async fn commit(&mut self, position: Position) -> Result<(), Failure> {
        self.store.apply(position, None);
        drop(self.store.commit("failed to do first commit after initial sync"));
        Ok(())
    }

    async fn clear(&mut self, position: Option<Position>) {
        let _wait = Wait::on("the index store");
        self.index.replace(self.index.empty_engine());
        self.store.clear(position).await;
    }

    /// The config monitor builds the next attempt of the index (`IndexRecoveryStager`).
    async fn rebuild(&mut self, reason: &str) -> Rebuild {
        crate::info!(MANAGER, "Witnessed exception requiring a new index. Committing and marking current index as recovering.", "stack_trace" => reason);
        self.store.commit("failed to commit index").await.ok();
        let reached = match self.position().await {
            Some(Position::Steady(_, token)) => token_time(&token),
            _ => None,
        };
        self.index.set_recovering(reached);
        Rebuild::Elsewhere
    }
}

/// Opens the store at `path` and replaces the content of `index` by the saved index.
async fn load(path: &Path, index: &Arc<LiveIndex>) -> anyhow::Result<Store> {
    // A changed view has the same version number but other documents.
    let identity = hex::encode(Sha256::digest(index.entry.definition.to_string()));
    let (store, restored) = Store::open(path, identity, index.empty_engine(), &index.store_threads).await?;
    let live = Arc::downgrade(index);
    store.on_saved(move |disk| {
        if let Some(index) = live.upgrade() {
            index.engine.write().unwrap_or_else(PoisonError::into_inner).vectors.offload(disk);
        }
    });
    index.replace(restored.unwrap_or_else(|| index.empty_engine()));
    index.clone().compact();
    Ok(store)
}

/// How many of the changes delete a document, and how many replace one. A scan only finds
/// documents that the index does not have yet.
fn count(engine: &RwLock<Engine>, changes: &[Change], position: &Position) -> (usize, usize) {
    let engine = engine.read().unwrap_or_else(PoisonError::into_inner);
    let is_known = |id: &Bson| engine.doc_of(id).is_some();
    let is_scan = matches!(position, Position::InitialSync(..));
    changes.iter().fold((0, 0), |(deletes, updates), change| match change {
        Change::Delete(_) => (deletes + 1, updates),
        Change::Upsert(document) | Change::Partial(document, _) => {
            (deletes, updates + usize::from(!is_scan && document.get("_id").is_some_and(is_known)))
        }
    })
}

/// Records an applied batch that leads to `position` and started with a change of `first`: its
/// time, the position, and the type of the `_id` (`IdTypeObservingDocumentIndexer`). Gives the time
/// of the position.
pub fn record(progress: &Progress, started: Instant, first: Option<&Bson>, position: &Position) -> Option<Timestamp> {
    progress.batches.since(started);
    let (phase, reached) = match position {
        Position::InitialSync(time, _) => (Status::InitialSync, Some(*time)),
        Position::Steady(_, token) => (Status::Steady, token_time(token)),
        Position::Exceeded(_) | Position::CollectionNotFound | Position::Dropped => return None,
    };
    first.into_iter().for_each(|id| progress.observe_id(phase, id));
    reached.inspect(|time| progress.set_reached(*time))
}

/// The `_id` of the first change.
pub fn first_id(changes: &[Change]) -> Option<&Bson> {
    changes.first().and_then(|change| match change {
        Change::Upsert(document) | Change::Partial(document, _) => document.get("_id"),
        Change::Delete(id) => Some(id),
    })
}

fn whole(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// Makes the changes searchable and gives their size in BSON, with the `_id` of each.
fn index(engine: &RwLock<Engine>, changes: &[Change], field_limit: Option<usize>) -> Result<usize, Failure> {
    let (mut deleted, mut upserted): (Vec<&Bson>, Vec<&Document>) = (Vec::new(), Vec::new());
    for change in changes {
        match change {
            Change::Upsert(document) | Change::Partial(document, _) => upserted.push(document),
            Change::Delete(id) => deleted.push(id),
        }
    }
    let reader = engine.read().unwrap_or_else(PoisonError::into_inner).snapshot();
    let encode = |document: &Document| {
        let fields = field_limit.map_or(0, |_| reader.indexed_fields(document));
        Ok((fields, id_bytes(document.get("_id").unwrap_or(&Bson::Null)) + document_bytes(document)?))
    };
    let mut segments: Vec<Analyzed> = Vec::new();
    let mut bytes: usize = deleted.iter().map(|id| id_bytes(id)).sum();
    for (segment, encoded) in reader.read(&upserted, encode) {
        // `AbstractDocumentWrapper.addIndexedVectorField`: once per document with a vector.
        INDEXES.vector_fields_indexed.add(whole(segment.with_vectors));
        segments.push(segment);
        for encoded in encoded {
            let (fields, size) = encoded.map_err(|e: anyhow::Error| Failure::from(e))?;
            if let Some(limit) = field_limit.filter(|limit| fields > *limit) {
                return Err(Failure::Exceeded(format!("Number of fields exceeded limit in a document: {fields} > {limit}")));
            }
            bytes += size;
        }
    }
    engine::delete(engine, &deleted);
    engine::add(engine, segments);
    Ok(bytes)
}

fn id_bytes(id: &Bson) -> usize {
    engine::id_key(id).len()
}

/// The size of `document` in BSON, without writing it out.
fn document_bytes(document: &Document) -> anyhow::Result<usize> {
    let mut counted = Counted(0);
    document.to_writer(&mut counted)?;
    Ok(counted.0)
}

struct Counted(usize);

impl std::io::Write for Counted {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use bson::doc;
    use bson::oid::ObjectId;

    use super::*;
    use crate::engine::{FieldName, Query};
    use crate::model::{CatalogEntry, IndexKey};
    use crate::stored::{StoredDefinition, UnknownFields};

    fn index() -> Arc<LiveIndex> {
        index_with(ObjectId::from_bytes([1; 12]))
    }

    /// An empty search index on `test.movies`.
    pub(crate) fn index_with(index_id: ObjectId) -> Arc<LiveIndex> {
        let collection_uuid = bson::Uuid::from_bytes([2; 16]);
        let definition = doc! {
            "indexID": index_id, "name": "default", "database": "test", "lastObservedCollectionName": "movies",
            "collectionUUID": collection_uuid, "mappings": {"dynamic": true}, "definitionVersion": 0_i64,
            "definitionVersionCreatedAt": "2024-01-02T03:04:05Z",
        };
        let stored = StoredDefinition::parse(&definition, UnknownFields::Reject).unwrap();
        let key = IndexKey { collection_uuid, index_name: "default".into() };
        let entry = CatalogEntry { key, index_id, definition, customer_definition: None, schema_version: 1 };
        Arc::new(LiveIndex::new(entry, stored, 0, Default::default()))
    }

    /// A fresh initial sync can read a document twice: a scan that starts again after an error,
    /// or the scan and then the change stream. The last version is kept, once.
    #[test]
    fn a_document_read_twice_during_initial_sync_is_kept_once() {
        let engine = RwLock::new(Engine::new("i", &doc! {"mappings": {"dynamic": true}}));
        let first = [Change::Upsert(doc! {"_id": 1, "t": "old"}), Change::Upsert(doc! {"_id": 2, "t": "x"})];
        let again = [Change::Upsert(doc! {"_id": 1, "t": "new"}), Change::Upsert(doc! {"_id": 1, "t": "newer"})];
        super::index(&engine, &first, None).unwrap();
        super::index(&engine, &again, None).unwrap();
        let engine = engine.read().unwrap();
        assert_eq!(engine.num_docs(), 2);
        let kept = engine.doc_of(&Bson::Int32(1)).and_then(|doc| engine.element(doc));
        assert_eq!(kept.and_then(|kept| kept.get_str("t").ok().map(str::to_owned)).as_deref(), Some("newer"));
    }

    #[test]
    fn the_documents_with_a_vector_are_counted() {
        let definition = doc! {"mappings": {"fields": {"v": {"type": "knnVector", "dimensions": 2, "similarity": "euclidean"}}}};
        let parsed = crate::definition::parse_stored(crate::definition::IndexKind::Search, &definition).unwrap();
        let engine = RwLock::new(Engine::new("i", &definition).with_vectors(crate::engine::vector::Schema::from(&parsed)));
        let before = INDEXES.vector_fields_indexed.get();
        let changes = [Change::Upsert(doc! {"_id": 1, "v": [1.0, 2.0]}), Change::Upsert(doc! {"_id": 2})];
        super::index(&engine, &changes, None).unwrap();
        assert!(INDEXES.vector_fields_indexed.get() > before);
    }

    fn titles(index: &LiveIndex, word: &str) -> Vec<Bson> {
        let engine = index.engine.read().unwrap();
        let hits = Query::term(&FieldName::path("title"), word).run(&engine);
        hits.iter().filter_map(|(doc, _)| engine.id_of(*doc)).collect()
    }

    fn upsert(id: i32, title: &str) -> Change {
        Change::Upsert(doc! {"_id": id, "title": title})
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_finds_what_was_committed_in_the_same_order() {
        let path = crate::scratch::Scratch::new("target-restart");
        let steady = Position::Steady("movies".into(), doc! {"_data": "82"});
        let mut target = IndexTarget::open(&path, index(), None).await.unwrap();
        target.apply(vec![upsert(3, "heat"), upsert(1, "heat"), upsert(2, "ronin")], steady.clone()).await.unwrap();
        target.apply(vec![Change::Delete(Bson::Int32(2)), upsert(3, "heat again")], steady.clone()).await.unwrap();
        target.store.commit("test").await.unwrap();
        assert_eq!(titles(&target.index, "heat"), [Bson::Int32(1), Bson::Int32(3)]);
        target.apply(vec![upsert(4, "heat")], Position::Dropped).await.unwrap();
        target.store.committed_position().await;
        drop(target);
        let restarted = index();
        crate::replication::durable::until_closed(&path).await;
        let target = IndexTarget::open(&path, restarted.clone(), None).await.unwrap();
        assert_eq!(target.position().await, Some(steady));
        assert_eq!((titles(&restarted, "heat"), titles(&restarted, "ronin")), (vec![Bson::Int32(1), Bson::Int32(3)], vec![]));
    }

    /// A restart reads a large saved index, and a query sees none or all of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_serves_the_index_only_once_it_is_whole() {
        let path = crate::scratch::Scratch::new("target-whole");
        let mut target = IndexTarget::open(&path, index(), None).await.unwrap();
        let steady = Position::Steady("movies".into(), doc! {"_data": "82"});
        target.apply((0..20_000).map(|id| upsert(id, "heat")).collect(), steady).await.unwrap();
        target.store.commit("test").await.unwrap();
        drop(target);
        crate::replication::durable::until_closed(&path).await;
        let (restarted, opened) = (index(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let (watched, done) = (restarted.clone(), opened.clone());
        let watcher = std::thread::spawn(move || {
            let mut seen = std::collections::BTreeSet::new();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                seen.insert(watched.engine.read().unwrap().num_docs());
            }
            seen
        });
        let target = IndexTarget::open(&path, restarted.clone(), None).await.unwrap();
        opened.store(true, std::sync::atomic::Ordering::Relaxed);
        let seen = watcher.join().unwrap();
        assert!(seen.iter().all(|docs| [0, 20_000].contains(docs)), "{seen:?}");
        assert_eq!(target.index.engine.read().unwrap().num_docs(), 20_000);
    }

    /// A saved index whose files are damaged or gone is dropped with its store: the restart has
    /// no position, so replication scans the collection again, and the index it builds then
    /// answers as before.
    #[rstest::rstest]
    #[case::damaged("damaged")]
    #[case::gone("gone")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_index_that_cannot_be_read_is_built_again_from_the_collection(#[case] how: &str) {
        let path = crate::scratch::Scratch::new(&format!("target-resync-{how}"));
        let steady = Position::Steady("movies".into(), doc! {"_data": "82"});
        let collection = || vec![upsert(1, "heat"), upsert(2, "ronin"), upsert(3, "heat")];
        let mut target = IndexTarget::open(&path, index(), None).await.unwrap();
        target.apply(collection(), steady.clone()).await.unwrap();
        target.store.commit("test").await.unwrap();
        drop(target);
        crate::replication::durable::until_closed(&path).await;
        let segments = path.with_extension("segments");
        for file in std::fs::read_dir(&segments).unwrap() {
            let file = file.unwrap().path();
            if how == "gone" {
                std::fs::remove_file(file).unwrap();
            } else {
                let mut bytes = std::fs::read(&file).unwrap();
                let third = bytes.len() / 3;
                bytes.iter_mut().skip(third).take(64).for_each(|byte| *byte ^= 0x55);
                std::fs::write(file, bytes).unwrap();
            }
        }
        let restarted = index();
        let mut target = IndexTarget::open(&path, restarted.clone(), None).await.unwrap();
        assert_eq!((target.position().await, restarted.engine.read().unwrap().num_docs()), (None, 0));
        target
            .apply(collection(), Position::InitialSync(Timestamp { time: 1, increment: 0 }, ScanPosition::Id(Bson::MinKey)))
            .await
            .unwrap();
        target.commit(steady.clone()).await.unwrap();
        target.store.commit("test").await.unwrap();
        drop(target);
        crate::replication::durable::until_closed(&path).await;
        let restarted = index();
        let target = IndexTarget::open(&path, restarted.clone(), None).await.unwrap();
        assert_eq!(target.position().await, Some(steady));
        assert_eq!((titles(&restarted, "heat"), titles(&restarted, "ronin")), (vec![Bson::Int32(1), Bson::Int32(3)], vec![Bson::Int32(2)]));
    }

    /// What a crash can leave of a store that was being created, and a file of something else.
    #[rstest::rstest]
    #[case::created(b"")]
    #[case::sized(&[0; 1 << 20])]
    #[case::foreign(b"a file of something else")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_without_a_whole_store_becomes_an_empty_one(#[case] content: &[u8]) {
        let path = crate::scratch::Scratch::new(&format!("target-unreadable-{}", content.len()));
        std::fs::write(&path, content).unwrap();
        let index = index();
        let mut target = IndexTarget::open(&path, index.clone(), None).await.unwrap();
        assert_eq!((target.position().await, index.engine.read().unwrap().num_docs()), (None, 0));
        target.apply(vec![upsert(1, "heat")], Position::Dropped).await.unwrap();
        assert_eq!(titles(&index, "heat"), [Bson::Int32(1)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_that_is_in_use_is_left_alone() {
        let path = crate::scratch::Scratch::new("target-in-use");
        let mut target = IndexTarget::open(&path, index(), None).await.unwrap();
        assert!(IndexTarget::open(&path, index(), None).await.is_err());
        target.apply(vec![upsert(1, "heat")], Position::Dropped).await.unwrap();
        target.store.commit("test").await.unwrap();
        let path_still_names_the_store = std::fs::metadata(&path).unwrap().len() > 0;
        assert!(path_still_names_the_store);
    }
}

#[cfg(test)]
#[path = "sync_bench.rs"]
mod sync_bench;

#[cfg(test)]
#[path = "exact_bench.rs"]
mod exact_bench;
