//! Writing the materialized view of one auto-embedding index (`MaterializedViewWriter`,
//! `AutoEmbeddingSortedIdCollectionScanner`). Replication hands over the changes of the source
//! collection; only texts that changed are embedded again. Only the view writer does this; every
//! mongot builds its index from the view.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bson::{Bson, Document, RawDocumentBuf, doc};
use futures::TryStreamExt;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use super::budget::{self, MemoryBudget};
use super::bundle::bundles;
use super::lease::{Lease, Leases};
use super::{Embedder, RateLimiter, view};
use crate::definition::{AutoEmbed, AutoEmbedding, get};
use crate::engine::id_key;
use crate::live::Change;
use crate::metrics::embedding::{Workload, stored};
use crate::metrics::progress::StreamMeters;
use crate::metrics::summary;
use crate::metrics::view::ViewMeters;
use crate::model::{CatalogEntry, Detail, Status};
use crate::replication::limits::Wait;
use crate::replication::mongod::{Cause, Failure, Mongod, RETRYABLE_CODES};
use crate::replication::{GENERATOR, Position, Rebuild, ScanPosition, Source, Target, first_id, record};
use crate::store::{DATABASE, MetadataError, Store, Stored};

const MANAGER: &str = "com.xgen.mongot.replication.mongodb.autoembedding.MaterializedViewManager";
const WRITE_ATTEMPTS: u32 = 3;
const RETRY_WAIT: Duration = Duration::from_secs(1);
const DUPLICATE_KEY: i32 = 11000;
const MEMORY_BUDGET_EXCEEDED: &str = "Global auto-embedding memory budget exceeded; batch will be retried";
/// The error codes of mongod that are counted, each with its counter and the reason it gives a
/// view that cannot be resolved (`MaterializedViewTransientException.Reason`).
const COUNTED_CODES: [(i32, &str, &str); 6] = [
    (14031, "mongodDiskFullErrors", "EXCEEDED_DISK_LIMIT"),
    (371, "mongodUserWritesBlockedErrors", "USER_WRITES_BLOCKED"),
    (433, "mongodSystemOverloadErrors", "SYSTEM_OVERLOADED"),
    (449, "mongodSystemOverloadErrors", "SYSTEM_OVERLOADED"),
    (450, "mongodSystemOverloadErrors", "SYSTEM_OVERLOADED"),
    (473, "mongodSystemOverloadErrors", "SYSTEM_OVERLOADED"),
];

/// Where a writer tells about itself: the status and meters of its view, and whether it found
/// the view's collection and lease, or else why not.
pub struct Reports {
    pub status: watch::Sender<Detail<Status>>,
    pub meters: Arc<ViewMeters>,
    pub resolution: Box<dyn Fn(Result<(), &'static str>) + Send>,
}

/// Whether a writer embeds and compares the whole collection before it follows its changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialSync {
    Run,
    /// Another definition version left the view as this one needs it.
    Skip,
}

/// The access that every view writer shares.
pub struct ViewAccess {
    pub embedder: Arc<Embedder>,
    pub mongod: Mongod,
    pub store: Store,
    pub leases: Leases,
    pub limiter: RateLimiter,
    pub budget: Arc<MemoryBudget>,
}

/// The writer of one view.
pub struct ViewWriter {
    access: Arc<ViewAccess>,
    /// Runs what changes the view or its lease, so that it can be waited for when the writer is
    /// stopped halfway.
    requests: TaskTracker,
    definition: AutoEmbedding,
    /// The name of the view's collection.
    name: String,
    /// The database of the source.
    database: String,
    /// The definition version that the lease tracks the status of.
    version: String,
    lease: Lease,
    status: watch::Sender<Detail<Status>>,
    meters: Arc<ViewMeters>,
    /// The next batch is the first of a scan cursor, which starts with the last document the
    /// view was compared up to.
    first_page: bool,
}

impl ViewAccess {
    /// Drops the collection of a view and then its lease, which is the only trace of the view.
    /// The drop goes through the writer's client, as in the reference.
    pub async fn drop_view(&self, name: &str) -> Stored<()> {
        self.mongod.client.database(crate::store::DATABASE).collection::<Document>(name).drop().await?;
        self.leases.delete(name).await
    }

    /// The documents of the view `name` that match `filter`, by the bytes of their `_id`. Read in
    /// `_id` order with majority read concern, as `getFindCommandClient`.
    async fn find(&self, name: &str, filter: Document) -> Result<HashMap<Vec<u8>, Document>, Failure> {
        let options = mongodb::options::CollectionOptions::builder().read_concern(mongodb::options::ReadConcern::majority()).build();
        let collection = self.mongod.client.database(crate::store::DATABASE).collection_with_options::<RawDocumentBuf>(name, options);
        let by_id = doc! {"_id": 1};
        // From their bytes, so that the user values in them stay as they are (`bsonx::FromRaw`).
        let found = collection.find(filter).sort(by_id.clone()).hint(mongodb::options::Hint::Keys(by_id)).await?;
        let rows: Vec<RawDocumentBuf> = found.try_collect().await?;
        by_key(&rows)
    }
}

/// Documents by the bytes of their `_id`.
fn by_key(rows: &[RawDocumentBuf]) -> Result<HashMap<Vec<u8>, Document>, Failure> {
    let document = |row: &RawDocumentBuf| Document::try_from(row.as_ref()).map_err(|_| Failure::malformed_reply());
    rows.iter().map(|row| document(row).map(|document| (key(&document), document))).collect()
}

impl Target for ViewWriter {
    fn index_type(&self) -> &'static str {
        "vector_search_auto_embedding"
    }

    async fn position(&self) -> Option<Position> {
        self.lease.position()
    }

    async fn set_status(&mut self, status: Status, message: Option<String>) {
        match status {
            Status::InitialSync | Status::Steady | Status::Failed if !self.lease.has_status(&self.version, status) => {
                let updated = self.lease.with_status(&self.version, status);
                if let Err(e) = self.write_lease(updated).await {
                    crate::warn!(MANAGER, "Failed to write the lease", "error" => e.to_string());
                }
            }
            Status::DoesNotExist => {
                crate::info!(MANAGER, "Source collection dropped; cleaning up its materialized view collection and lease", "collectionName" => &self.name);
                if let Err(e) = self.access.drop_view(&self.name).await {
                    crate::warn!(MANAGER, "Failed to drop the materialized view collection of a dropped source collection; leaving its lease for the stale-lease GC", "error" => e.to_string());
                }
            }
            _ => {}
        }
        self.meters.progress.set_status(status);
        self.status.send_replace(Detail::new(status, message));
    }

    /// Brings the view up to `position`. Gives the size of the source documents.
    async fn apply(&mut self, changes: Vec<Change>, position: Position) -> Result<u64, Failure> {
        let _wait = Wait::on("the materialized view to take changes in");
        let (started, first) = (Instant::now(), first_id(&changes).cloned());
        let source_bytes = changes.iter().map(size).sum::<u64>();
        let mut deletes = Vec::new();
        let mut stored = match &position {
            // A scan batch moves the scan on, or starts a scan that resumes at its last document.
            Position::InitialSync(_, ScanPosition::Id(last))
                if *last != self.scanned() || (self.first_page && first.as_ref() == Some(last)) =>
            {
                // The scan reads from the last compared document again, so the first page does too.
                let after = if std::mem::take(&mut self.first_page) { "$gte" } else { "$gt" };
                let bound = |operator: &str, id: Bson| doc! {"$expr": {operator: ["$_id", literal(id)]}};
                let range = doc! {"$and": [bound(after, self.scanned()), bound("$lte", last.clone())]};
                let scanned: Vec<Vec<u8>> = changes.iter().map(changed_key).collect();
                let mut stored = self.access.find(&self.name, range).await?;
                // The scan did not find these: the collection no longer has them.
                stored.retain(|key, view| {
                    let is_kept = scanned.contains(key);
                    deletes.extend((!is_kept).then(|| delete(view.get("_id").cloned())));
                    is_kept
                });
                stored
            }
            _ if changes.is_empty() => {
                self.commit(position.clone()).await?;
                record(&self.meters.progress, started, None, &position);
                return Ok(0);
            }
            // As in the reference, a change is written without reading the view.
            _ => HashMap::new(),
        };
        let (mut updates, mut embedded) = (Vec::new(), Vec::new());
        for change in changes {
            let document = match change {
                Change::Upsert(document) => document,
                Change::Partial(document, paths) => {
                    embedded.push(Pending { document, stored: Document::new(), set: Some(paths) });
                    continue;
                }
                Change::Delete(id) => {
                    deletes.push(delete(Some(id)));
                    continue;
                }
            };
            let stored = stored.remove(&key(&document)).unwrap_or_default();
            if !view::is_current(&document, &stored, &self.definition) {
                embedded.push(Pending { document, stored, set: None });
            }
        }
        let bytes = budget::estimate(embedded.iter().map(|pending| &pending.document), &self.definition.fields);
        let _reserved = self.access.budget.reserve(bytes).ok_or_else(|| Failure::Transient(Cause::own(0, MEMORY_BUDGET_EXCEEDED)))?;
        let part_size = self.access.budget.part_size(bytes, embedded.len());
        let workload = if matches!(position, Position::InitialSync(..)) { Workload::CollectionScan } else { Workload::ChangeStream };
        // Each part is written before the next is embedded, so only one part's embeddings are held.
        for part in embedded.chunks(part_size) {
            updates.extend(self.embed(part, workload).await?);
            if part.len() < embedded.len() {
                self.write("update", "updates", std::mem::take(&mut updates)).await?;
            }
        }
        self.write("update", "updates", updates).await?;
        self.write("delete", "deletes", deletes).await?;
        self.commit(position.clone()).await?;
        record(&self.meters.progress, started, first.as_ref(), &position);
        Ok(source_bytes)
    }

    fn scan_opened(&mut self) {
        self.first_page = true;
    }

    /// Deletes the documents of the view after the last one of the collection.
    async fn scan_finished(&mut self, scan: &ScanPosition) -> Result<(), Failure> {
        let ScanPosition::Id(last) = scan else {
            return Ok(());
        };
        let beyond = self.access.find(&self.name, doc! {"$expr": {"$gt": ["$_id", literal(last.clone())]}}).await?;
        let deletes = beyond.into_values().map(|view| delete(view.get("_id").cloned())).collect();
        self.write("delete", "deletes", deletes).await
    }

    /// Records in the lease that the view is written up to `position`. As in the reference, this
    /// follows every batch of the scan and of the change stream, also one without changes:
    /// mongod answers at least once per `changeStreamMaxTimeMs`, and other servers judge the view by its lease.
    async fn commit(&mut self, position: Position) -> Result<(), Failure> {
        let checkpoint = self.lease.checkpointed(&self.database, position);
        self.write_lease(checkpoint).await.map_err(|e| Failure::Transient(Cause::own(0, &e.to_string())))
    }

    /// A new scan compares the view with the collection, so the view keeps its documents and
    /// only what differs is embedded again.
    async fn clear(&mut self, _position: Option<Position>) {
        self.lease.restart();
    }

    fn failed(&self, during: Status) {
        self.meters.progress.failed(during);
    }

    fn stream_meters(&self) -> Option<StreamMeters> {
        Some(self.meters.progress.stream.clone())
    }

    async fn rebuild(&mut self, reason: &str) -> Rebuild {
        crate::info!(GENERATOR, "Resync triggered during steady state replication for auto-embedding index", "stack_trace" => reason);
        Rebuild::InPlace
    }
}

impl ViewWriter {
    /// Makes sure the view exists and reads its lease, however often that takes.
    pub async fn open(
        access: Arc<ViewAccess>,
        requests: TaskTracker,
        definition: AutoEmbedding,
        entry: &CatalogEntry,
        initial_sync: InitialSync,
        reports: Reports,
    ) -> Self {
        let Reports { status, meters, resolution } = reports;
        let source = Source::new(entry, &[]);
        let version = crate::stored::version(&entry.definition).to_string();
        let name = view::name(entry.index_id, &definition);
        let lease = loop {
            let (access, name, source) = (access.clone(), name.clone(), source.clone());
            let (definition, version) = (definition.clone(), version.clone());
            let opened = async move { Self::open_lease(&access, &name, &source, &definition, &version, initial_sync).await };
            let (reason, error) = match requests.spawn(opened).await {
                Ok(Ok(lease)) => {
                    resolution(Ok(()));
                    break lease;
                }
                Err(e) => ("COLLECTION_RESOLUTION_FAILED", e.to_string()),
                Ok(Err((reason, e))) => (reason, e.to_string()),
            };
            resolution(Err(reason));
            crate::warn!(MANAGER, "Failed to resolve the materialized view, will retry", "error" => error);
            tokio::time::sleep(RETRY_WAIT).await;
        };
        Self { access, requests, definition, name, database: source.database, version, lease, status, meters, first_page: false }
    }

    async fn open_lease(
        access: &ViewAccess,
        name: &str,
        source: &Source,
        definition: &AutoEmbedding,
        version: &str,
        initial_sync: InitialSync,
    ) -> Result<Lease, (&'static str, MetadataError)> {
        let resolved = view::resolve(&access.store, name, (&source.database, &source.collection)).await;
        let uuid = resolved.map_err(|e| (unresolved(&e), e))?;
        let metadata = view::metadata(name, &uuid, definition);
        let fresh = Lease::new(name, (source.collection_uuid, &source.collection), version, metadata);
        // `initializeLease` gives every failure this reason.
        let stored = access.leases.read(name).await.map_err(|e| ("LEASE_OPERATION_FAILED", e))?;
        Ok(stored.map_or(fresh, |lease| lease.for_version(&source.database, version, initial_sync)))
    }

    /// The last `_id` of the running scan; the view is compared with the collection up to here.
    fn scanned(&self) -> Bson {
        match self.lease.position() {
            Some(Position::InitialSync(_, ScanPosition::Id(last))) => last,
            _ => Bson::MinKey,
        }
    }

    async fn write_lease(&mut self, lease: Lease) -> Stored<()> {
        let (access, current, updated) = (self.access.clone(), self.lease.clone(), lease.clone());
        let written = self.requests.spawn(async move { access.leases.write(&current, &updated).await }).await;
        written.map_err(mongodb::error::Error::custom)??;
        self.lease = lease;
        Ok(())
    }

    /// The statements that replace the view documents of source documents. An embedding that the
    /// stored view document has of the same text is used again. The documents that want texts
    /// are embedded in [`bundles`].
    async fn embed(&self, documents: &[Pending], workload: Workload) -> Result<Vec<Document>, Failure> {
        let mut slots: Vec<Vec<Slot>> = documents.iter().map(|pending| self.slots(pending)).collect();
        for bundle in bundles(slots.iter().map(|slots| slots.iter().any(Slot::is_wanted))) {
            let wanted: Vec<(&AutoEmbed, &str)> = bundle
                .iter()
                .filter_map(|&position| slots.get(position))
                .flatten()
                .filter(|slot| slot.is_wanted())
                .map(|slot| (slot.field, slot.text))
                .collect();
            let embeddings = self.access.embedder.embed_bundle(wanted, workload).await?;
            for &position in &bundle {
                for slot in slots.get_mut(position).into_iter().flatten().filter(|slot| slot.is_wanted()) {
                    slot.vector = embeddings.get(slot.field, slot.text).cloned();
                }
            }
        }
        let statement = |(pending, slots): (&Pending, Vec<Slot>)| {
            let embedded: Vec<(&str, &str, Bson)> =
                slots.into_iter().filter_map(|slot| Some((slot.field.path.as_str(), slot.text, slot.vector?))).collect();
            let (document, id) = (&pending.document, pending.document.get("_id"));
            match pending.set {
                Some(_) => doc! {"q": {"_id": id}, "u": {"$set": view::partial(document, &self.definition, &embedded)}},
                None => doc! {"q": {"_id": id}, "u": view::document(document, &self.definition, &embedded), "upsert": true},
            }
        };
        Ok(documents.iter().zip(slots).map(statement).collect())
    }

    /// The text of each field the write of `pending` embeds, with the embedding that its stored
    /// view document has of it.
    fn slots<'a>(&'a self, pending: &'a Pending) -> Vec<Slot<'a>> {
        let Pending { document, stored, set } = pending;
        let is_written = |field: &&AutoEmbed| set.as_ref().is_none_or(|paths| paths.contains(&field.path));
        let slot = |field: &'a AutoEmbed| {
            let text = text(document, field)?;
            let path = field.path.as_str();
            let vector = view::embedding(stored, path).filter(|_| view::stored_hash(stored, path) == Some(&view::text_hash(text)));
            Some(Slot { field, text, vector: vector.cloned() })
        };
        self.definition.fields.iter().filter(is_written).filter_map(slot).collect()
    }

    /// Runs unordered, majority-acknowledged statements, and those that failed for a moment again.
    async fn write(&self, command: &str, list: &str, mut statements: Vec<Document>) -> Result<(), Failure> {
        let mut problem =
            Cause::own(0, "Failed to write to materialized view due to too many sub-retry attempts, will retry the whole batch.");
        for _ in 0..WRITE_ATTEMPTS {
            if statements.is_empty() {
                return Ok(());
            }
            self.access.limiter.acquire().await;
            let mut body = doc! {command: &self.name};
            body.insert(list, &statements);
            body.extend(doc! {"ordered": false, "writeConcern": {"w": "majority"}});
            record_bulk_write(&statements);
            let access = self.access.clone();
            let written = async move { access.mongod.run::<Reply>(DATABASE, body, None).await };
            let request = self
                .requests
                .spawn(stored("materializedViewWriter.materializedViewCollection", "materializedViewBulkWrite", written))
                .await;
            match request.unwrap_or_else(|e| Err(Failure::Transient(Cause::own(0, &e.to_string())))) {
                Ok(reply) => {
                    let failed = reply.write_errors;
                    if !failed.is_empty() {
                        crate::metrics::count("materializedViewWriter.partialBulkWriteErrors", &[]);
                    }
                    failed.iter().for_each(|error| count(error.code));
                    if failed.iter().any(|error| error.code == DUPLICATE_KEY) {
                        return Err(Failure::Fenced);
                    }
                    if let Some(error) = failed.iter().find(|e| !RETRYABLE_CODES.contains(&e.code) && !is_counted(e.code)) {
                        let problem = format!("Failed to write to materialized view due to non-retryable error: {}", error.errmsg);
                        return Err(Failure::Rejected(problem));
                    }
                    statements = failed.iter().filter_map(|error| statements.get(error.index).cloned()).collect();
                }
                Err(Failure::Transient(cause) | Failure::Resync(cause)) => {
                    count(cause.code);
                    let retried = RETRYABLE_CODES.contains(&cause.code) && !is_counted(cause.code);
                    problem = cause;
                    if !retried {
                        break;
                    }
                    tokio::time::sleep(RETRY_WAIT).await;
                }
                Err(other) => return Err(other),
            }
        }
        if statements.is_empty() { Ok(()) } else { Err(Failure::Transient(problem)) }
    }
}

#[derive(serde::Deserialize)]
struct Reply {
    #[serde(rename = "writeErrors", default)]
    write_errors: Vec<WriteError>,
}

#[derive(serde::Deserialize)]
struct WriteError {
    index: usize,
    code: i32,
    errmsg: String,
}

fn record_bulk_write(statements: &[Document]) {
    let bytes = statements.iter().filter_map(|statement| bson::serialize_to_vec(statement).ok()).map(|bytes| bytes.len()).sum::<usize>();
    let whole = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
    summary("materializedViewWriter.bulkWriteNumDocs", &[]).record(whole(statements.len()));
    summary("materializedViewWriter.bulkWritePayloadSize", &[]).record(whole(bytes));
}

/// Why the view's collection could not be resolved, from the failure `error`.
fn unresolved(error: &MetadataError) -> &'static str {
    let reason = COUNTED_CODES.iter().find(|(code, ..)| Some(*code) == error.code()).map(|(.., reason)| *reason);
    reason.unwrap_or("COLLECTION_RESOLUTION_FAILED")
}

fn is_counted(code: i32) -> bool {
    COUNTED_CODES.iter().any(|(counted, ..)| *counted == code)
}

fn count(code: i32) {
    if let Some((_, counter, _)) = COUNTED_CODES.iter().find(|(counted, ..)| *counted == code) {
        crate::metrics::count(&format!("materializedViewWriter.{counter}"), &[]);
    }
}

/// The text of an autoEmbed field; an empty one is not embedded.
pub(super) fn text<'a>(document: &'a Document, field: &AutoEmbed) -> Option<&'a str> {
    get(document, &field.path)?.as_str().filter(|text| !text.is_empty())
}

fn size(change: &Change) -> u64 {
    let Some(document) = change.document() else { return 0 };
    bson::serialize_to_vec(document).map_or(0, |bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX))
}

fn delete(id: Option<Bson>) -> Document {
    doc! {"q": {"_id": id}, "limit": 1}
}

fn literal(value: Bson) -> Document {
    doc! {"$literal": value}
}

fn key(document: &Document) -> Vec<u8> {
    id_key(document.get("_id").unwrap_or(&Bson::Null))
}

fn changed_key(change: &Change) -> Vec<u8> {
    match change {
        Change::Upsert(document) | Change::Partial(document, _) => key(document),
        Change::Delete(id) => id_key(id),
    }
}

/// A source document to write to the view, with the view document stored for it when that was
/// read, and the embedded paths of a `$set` when the write is one.
struct Pending {
    document: Document,
    stored: Document,
    set: Option<Vec<String>>,
}

/// The text of one field of a document, and its embedding once it is known.
struct Slot<'a> {
    field: &'a AutoEmbed,
    text: &'a str,
    vector: Option<Bson>,
}

impl Slot<'_> {
    fn is_wanted(&self) -> bool {
        self.vector.is_none()
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
