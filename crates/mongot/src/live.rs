//! One live index generation: its engines, its status and the state of its synonym mappings.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use bson::Timestamp;

use crate::definition::{AUTO_EMBED_ROOT, AutoEmbed, AutoEmbedding, IndexKind, set};
use crate::engine::vector::Schema;
use crate::engine::{self, Engine};
use crate::metrics::index::{IndexMeters, size};
use crate::model::{CatalogEntry, Detail, Generation, Status};
use crate::panics;
use crate::stored::StoredDefinition;

/// One change to the indexed documents.
#[derive(Debug, PartialEq)]
pub enum Change {
    Upsert(bson::Document),
    /// An update that a materialized view takes as a `$set` of the copied fields and of the
    /// embeddings of these embedded paths ([`crate::embedding::partial`]).
    Partial(bson::Document, Vec<String>),
    Delete(bson::Bson),
}

impl Change {
    /// The new document, unless the change deletes it.
    pub fn document(&self) -> Option<&bson::Document> {
        match self {
            Self::Upsert(document) | Self::Partial(document, _) => Some(document),
            Self::Delete(_) => None,
        }
    }
}

/// One index generation that this server builds and serves.
pub struct LiveIndex {
    pub entry: CatalogEntry,
    pub stored: StoredDefinition,
    /// What the materialized view holds that the index is built from, if it is.
    pub embedding: Option<AutoEmbedding>,
    /// The fields that are embedded when a document is indexed.
    pub texts: Vec<AutoEmbed>,
    /// Counts the builds of the index: a changed definition and a rebuild after a lost change
    /// stream position each get the next number.
    pub number: u32,
    /// Java's `Generation`: the user version counts the builds of the index, and the attempt the
    /// rebuilds of one user version after a failure. Both go in the generation id of the meters.
    pub generation: Generation,
    pub engine: RwLock<Engine>,
    status: RwLock<Detail<Status>>,
    /// Set once the documents that were stored before a restart can be searched.
    pub loaded: AtomicBool,
    /// Has a receiver for every store thread of the index that has not closed its files yet, so
    /// that `closed` tells when nothing writes them any more.
    pub store_threads: tokio::sync::watch::Sender<()>,
    /// Set when the index is dropped or replaced, which stops the work that still builds it.
    pub retired: std::sync::Arc<AtomicBool>,
    /// The type in the tag `indexType` of the meters.
    pub kind: &'static str,
    pub meters: IndexMeters,
    /// Held while segments of the engine are merged.
    compacting: Mutex<()>,
}

impl LiveIndex {
    pub fn new(entry: CatalogEntry, stored: StoredDefinition, number: u32, generation: Generation) -> Self {
        let embedding = stored.definition.auto_embedding();
        let kind = match (stored.identity.kind, embedding.is_some()) {
            (IndexKind::Search, false) => "search",
            (IndexKind::Search, true) => "search_auto_embedding",
            (IndexKind::VectorSearch, false) => "vector_search",
            (IndexKind::VectorSearch, true) => "vector_search_auto_embedding",
        };
        let meters = IndexMeters::new(&entry.index_id.to_hex(), generation, kind);
        meters.set_status(Status::NotStarted);
        Self {
            engine: RwLock::new(new_engine(&entry, &stored, embedding.is_some())),
            embedding,
            texts: stored.definition.text_fields(),
            // As in the reference, until replication has read where the index is. No staged build takes
            // the place of an index that may still turn out to serve queries.
            status: RwLock::new(Detail::new(Status::Unknown, None)),
            loaded: false.into(),
            store_threads: tokio::sync::watch::Sender::new(()),
            retired: std::sync::Arc::default(),
            kind,
            meters,
            compacting: Mutex::default(),
            entry,
            stored,
            number,
            generation,
        }
    }

    pub fn detail(&self) -> Detail<Status> {
        self.status.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn status(&self) -> Status {
        self.detail().status_code
    }

    /// Brings the meters of what the index holds up to date. `bytes` is its size on disk.
    pub fn measure(&self, bytes: u64) {
        let engine = self.engine.read().unwrap_or_else(PoisonError::into_inner);
        let (segments, all_documents) = engine.segments();
        self.meters.set_stored(bytes);
        self.meters.documents.set(size(engine.num_docs()));
        self.meters.all_documents.set_count(all_documents);
        self.meters.segments.set_count(segments);
        self.meters.fields.set_count(engine.fields().count());
        if engine.has_embedded() && self.kind == "search" {
            let live = crate::overrides::feature_flag("enableAccurateNumEmbeddedRootDocsMetric") == Some(true);
            self.meters.set_embedded_roots(std::time::Instant::now(), || engine.roots(live));
        }
        if let Some(vectors) = &self.meters.vectors {
            vectors.set_count(engine.live_docs().count());
        }
    }

    /// The documents of its collection that the index holds.
    pub fn num_docs(&self) -> u64 {
        self.engine.read().unwrap_or_else(PoisonError::into_inner).num_docs()
    }

    pub fn set_status(&self, status: Status, message: Option<String>) {
        self.meters.set_status(status);
        *self.status.write().unwrap_or_else(PoisonError::into_inner) = Detail::new(status, message);
    }

    /// The materialized view `name` that this generation is built from is found, or else why not.
    pub fn set_view_resolution(&self, name: &str, resolution: Result<(), &str>) {
        let view = crate::metrics::view::generation(&self.entry.index_id.to_hex(), self.generation.user_version);
        self.meters.set_resolution(&view, name, resolution);
    }

    /// Serves what it has, as of `optime`, while a replacement is built.
    pub fn set_recovering(&self, optime: Option<Timestamp>) {
        const MESSAGE: &str = "Recovering: The index has encountered an issue and is attempting automatic recovery.";
        self.meters.set_status(Status::RecoveringNonTransient);
        let recovering = Detail { optime, ..Detail::new(Status::RecoveringNonTransient, Some(MESSAGE.to_owned())) };
        *self.status.write().unwrap_or_else(PoisonError::into_inner) = recovering;
    }

    /// An index without documents for this definition.
    pub fn empty_engine(&self) -> Engine {
        new_engine(&self.entry, &self.stored, self.embedding.is_some())
    }

    /// Replaces every indexed document by those of `engine`. The synonym mappings stay.
    pub fn replace(&self, mut engine: Engine) {
        let mut current = self.engine.write().unwrap_or_else(PoisonError::into_inner);
        std::mem::swap(&mut engine.synonyms, &mut current.synonyms);
        let replaced = std::mem::replace(&mut *current, engine);
        // Freeing a large index takes time that queries need not wait for.
        drop(current);
        drop(replaced);
    }

    /// Starts merging segments of the engine, and building the graphs of its vectors, on a thread
    /// of its own, if none does so yet.
    pub fn compact(self: Arc<Self>) {
        if !self.engine.read().unwrap_or_else(PoisonError::into_inner).needs_compaction() {
            return;
        }
        std::thread::spawn(move || {
            if let Ok(_merging) = self.compacting.try_lock() {
                panics::run("failed to merge segments", || engine::compact_within(&self.engine, crate::memory::has_room));
            }
        });
    }

    /// Merges segments and builds the graphs of vectors until nothing waits.
    pub fn finish_compaction(&self) {
        let _merging = self.compacting.lock().unwrap_or_else(PoisonError::into_inner);
        engine::compact_within(&self.engine, crate::memory::has_room);
    }

    /// The engine as it is now, for a query.
    pub fn searcher(&self) -> Engine {
        self.engine.read().unwrap_or_else(PoisonError::into_inner).snapshot()
    }
}

/// `of_view` tells that the index is built from a materialized view.
fn new_engine(entry: &CatalogEntry, stored: &StoredDefinition, of_view: bool) -> Engine {
    // As it was validated; what the user wrote can have nulls in place of absent fields.
    let mut definition = stored.definition.to_internal();
    if of_view && let Ok(mappings) = definition.get_document_mut("mappings") {
        // The view's own fields are not searched as text.
        let own = bson::doc! {"type": "document", "dynamic": false};
        set(mappings, &format!("fields.{AUTO_EMBED_ROOT}"), own.into());
    }
    Engine::new(&entry.key.index_name, &definition).with_vectors(Schema::from(&stored.definition))
}

#[cfg(test)]
mod tests {
    use bson::{Document, doc, oid::ObjectId};
    use rstest::rstest;

    use super::*;
    use crate::model::IndexKey;
    use crate::stored::UnknownFields;

    /// A null stands for an absent field when the definition is validated, so the index is
    /// built from the validated definition and not from what the user wrote.
    #[rstest]
    #[case::dynamic(doc! {"mappings": {"dynamic": null, "fields": {"genre": {"type": "token"}}}}, doc! {"mappings": {"dynamic": false, "fields": {"genre": {"type": "token"}}}})]
    #[case::fields(doc! {"mappings": {"dynamic": false, "fields": null}}, doc! {"mappings": {"dynamic": false}})]
    #[case::synonyms(doc! {"mappings": {"dynamic": true}, "synonyms": null}, doc! {"mappings": {"dynamic": true}})]
    fn a_definition_with_nulls_is_built_as_it_was_validated(#[case] customer: Document, #[case] validated: Document) {
        let (index_id, collection_uuid) = (ObjectId::from_bytes([1; 12]), bson::Uuid::from_bytes([2; 16]));
        let mut definition = doc! {
            "indexID": index_id, "name": "default", "database": "test", "lastObservedCollectionName": "movies",
            "collectionUUID": collection_uuid, "definitionVersion": 0_i64, "definitionVersionCreatedAt": "2024-01-02T03:04:05Z",
        };
        definition.extend(validated);
        let stored = StoredDefinition::parse(&definition, UnknownFields::Reject).unwrap();
        let key = IndexKey { collection_uuid, index_name: "default".into() };
        let entry = CatalogEntry { key, index_id, definition, customer_definition: Some(customer), schema_version: 1 };
        let index = LiveIndex::new(entry, stored, 0, Generation::default());
        assert_eq!(index.searcher().problem, None);
    }
}
