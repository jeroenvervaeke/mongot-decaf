//! Writing the materialized view of one auto-embedding index (`MaterializedViewWriter`,
//! `AutoEmbeddingSortedIdCollectionScanner`). Replication hands over the changes of the source
//! collection; only texts that changed are embedded again. Only the view writer does this; every
//! mongot builds its index from the view.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bson::{Bson, Document, Timestamp, doc};
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use bulk::unresolved;
use embed::Pending;

use super::budget::{self, MemoryBudget};
use super::lease::{Lease, Leases};
use super::scan_read::ScanRead;
use super::{Embedder, RateLimiter, view};
use crate::definition::{AutoEmbed, AutoEmbedding, get};
use crate::engine::id_key;
use crate::live::Change;
use crate::metrics::embedding::Workload;
use crate::metrics::progress::StreamMeters;
use crate::metrics::view::ViewMeters;
use crate::model::{CatalogEntry, Detail, Status};
use crate::replication::limits::Wait;
use crate::replication::mongod::{Cause, Failure, Mongod};
use crate::replication::{GENERATOR, Position, Rebuild, ScanPosition, Source, Target, first_id, record};
use crate::store::{MetadataError, Store, Stored};

const MANAGER: &str = "com.xgen.mongot.replication.mongodb.autoembedding.MaterializedViewManager";
const RETRY_WAIT: Duration = Duration::from_secs(1);
const MEMORY_BUDGET_EXCEEDED: &str = "Global auto-embedding memory budget exceeded; batch will be retried";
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
    /// How the view is read while a scan cursor of the source is open.
    scan: Option<ScanRead>,
}

impl ViewAccess {
    /// Drops the collection of a view and then its lease, which is the only trace of the view.
    /// The drop goes through the writer's client, as in the reference.
    pub async fn drop_view(&self, name: &str) -> Stored<()> {
        self.mongod.client.database(crate::store::DATABASE).collection::<Document>(name).drop().await?;
        self.leases.delete(name).await
    }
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
            Position::InitialSync(_, ScanPosition::Id(last)) if self.is_scan_batch(last, first.as_ref()) => {
                let scanned: Vec<Vec<u8>> = changes.iter().map(changed_key).collect();
                let from = self.scanned();
                let scan = self.scan.as_mut().ok_or_else(|| Failure::Unexpected("a scan batch without a scan".to_owned()))?;
                let mut stored = scan.next(&self.name, from, Some(last.clone())).await?;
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

    fn scan_opened(&mut self, sync: &Mongod, read_after: Timestamp) {
        self.scan = Some(ScanRead::new(sync.clone(), read_after));
    }

    fn scan_exhausted(&mut self) {
        self.scan.iter_mut().for_each(ScanRead::exhausted);
    }

    /// Deletes the documents of the view after the last one of the collection, when the last
    /// batch was empty and so did not read the view to its end.
    async fn scan_finished(&mut self, scan: &ScanPosition) -> Result<(), Failure> {
        let from = self.scanned();
        let (ScanPosition::Id(_), Some(read)) = (scan, self.scan.as_mut().filter(|read| read.is_last_page())) else {
            return Ok(());
        };
        let beyond = read.next(&self.name, from, None).await?;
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
        Self { access, requests, definition, name, database: source.database, version, lease, status, meters, scan: None }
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

    /// Whether a batch that leads to `last` and starts with `first` comes from the scan.
    fn is_scan_batch(&self, last: &Bson, first: Option<&Bson>) -> bool {
        *last != self.scanned() || (self.scan.as_ref().is_some_and(ScanRead::is_first_page) && first == Some(last))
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

fn key(document: &Document) -> Vec<u8> {
    id_key(document.get("_id").unwrap_or(&Bson::Null))
}

fn changed_key(change: &Change) -> Vec<u8> {
    match change {
        Change::Upsert(document) | Change::Partial(document, _) => key(document),
        Change::Delete(id) => id_key(id),
    }
}

#[path = "writer_bulk.rs"]
mod bulk;
#[path = "writer_embed.rs"]
mod embed;

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
