//! The commands that read one index's collection, and how their documents become changes.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use bson::oid::ObjectId;
use bson::{Bson, Document, Timestamp, doc};
use serde::Deserialize;

use super::durable::ScanPosition;
use super::mongod::{Cause, Failure, STREAM_EVENT};
use crate::bsonx::{self, FromRaw};
use crate::definition::AutoEmbedding;
use crate::embedding::dependencies::Dependencies;
use crate::embedding::dependencies::ViewDecision;
use crate::embedding::partial::{Fallback, Update, Write};
use crate::live::Change;
use crate::metrics::progress::UpdateToDelete;
use crate::model::CatalogEntry;

/// A change stream event, as far as mongot reads it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// The resume token of the event.
    #[serde(rename = "_id", deserialize_with = "bsonx::exact")]
    pub id: Document,
    pub operation_type: String,
    #[serde(default, deserialize_with = "bsonx::exact_option")]
    document_key: Option<Document>,
    #[serde(default, deserialize_with = "bsonx::exact_option")]
    full_document: Option<Document>,
    update_description: Option<UpdateDescription>,
    /// The new namespace of a renamed collection.
    pub to: Option<RenameTarget>,
    /// Its size in bytes as mongod sent it.
    #[serde(skip)]
    pub size: usize,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct UpdateDescription {
    #[serde(deserialize_with = "bsonx::exact")]
    updated_fields: Document,
    removed_fields: Vec<String>,
    truncated_arrays: Vec<TruncatedArray>,
}

#[derive(Debug, Deserialize)]
struct TruncatedArray {
    field: String,
}

#[derive(Debug, Deserialize)]
pub struct RenameTarget {
    pub coll: String,
}

impl FromRaw for Event {
    fn from_raw(raw: &bson::RawDocument) -> Result<Self, String> {
        let event: Self = bson::deserialize_from_slice(raw.as_bytes()).map_err(|e| e.to_string())?;
        Ok(Self { size: raw.as_bytes().len(), ..event })
    }
}

impl UpdateDescription {
    fn paths(&self) -> Update<'_> {
        let truncated = self.truncated_arrays.iter().map(|array| array.field.as_str());
        Update { updated: &self.updated_fields, removed: self.removed_fields.iter().map(String::as_str).chain(truncated).collect() }
    }
}

impl Event {
    /// True for an event that changes one document, false for one about the collection.
    pub fn is_document_change(&self) -> bool {
        matches!(self.operation_type.as_str(), "insert" | "update" | "replace" | "delete")
    }

    /// The document the event is about, as bytes that compare.
    pub fn key(&self) -> Vec<u8> {
        self.document_key.as_ref().and_then(|key| bson::serialize_to_vec(key).ok()).unwrap_or_default()
    }
}

/// What mongot reads for one index: the collection and the pipeline stages its definition adds.
#[derive(Clone)]
pub struct Source {
    pub index_id: ObjectId,
    /// The index definition, for log lines.
    pub definition: String,
    pub database: String,
    pub collection_uuid: bson::Uuid,
    /// The collection's name as last resolved from its UUID.
    pub collection: String,
    /// Off once mongod rejected `matchCollectionUUIDForUpdateLookup`.
    pub match_collection_uuid: bool,
    /// The key under which scan and change stream keep the source `_id` and the view's
    /// deleted flag, so view stages cannot overwrite them.
    namespace: String,
    view: Vec<Document>,
    pub projection: Option<Document>,
    /// The paths the index reads or stores; `None` when it uses every path.
    used_paths: Option<UsedPaths>,
    excluded_change_stream_fields: Vec<String>,
    /// What the materialized view of the index holds, when this is its source, and for an index
    /// on a view what it depends on.
    partial_updates: Option<(AutoEmbedding, Option<Dependencies>)>,
}

impl Source {
    /// The collection of the index, seen through the index's view if it has one.
    pub fn new(entry: &CatalogEntry, excluded_change_stream_fields: &[String]) -> Self {
        let namespace = entry.index_id.to_hex();
        // The served definition, as the reference: a lost update leaves a newer customer definition.
        let definition = &entry.definition;
        let view = entry.definition.get_document("view");
        let stages = view.and_then(|view| view.get_array("effectivePipeline"));
        let collection = entry.definition.get_str("lastObservedCollectionName").unwrap_or_default();
        Self {
            index_id: entry.index_id,
            definition: entry.definition.to_string(),
            database: entry.database().to_owned(),
            collection_uuid: entry.key.collection_uuid,
            collection: collection.to_owned(),
            match_collection_uuid: true,
            projection: scan_projection(definition, &namespace),
            used_paths: used_paths(definition),
            namespace,
            view: stages.into_iter().flatten().filter_map(Bson::as_document).cloned().collect(),
            excluded_change_stream_fields: excluded_change_stream_fields.to_vec(),
            partial_updates: None,
        }
    }

    /// The materialized view `name` of an index. It holds what the index's own view leaves.
    pub fn materialized_view(entry: &CatalogEntry, name: &str, uuid: bson::Uuid) -> Self {
        let database = crate::store::DATABASE.to_owned();
        Self { database, collection_uuid: uuid, collection: name.to_owned(), view: Vec::new(), ..Self::new(entry, &[]) }
    }

    pub fn is_view(&self) -> bool {
        !self.view.is_empty()
    }

    /// The scan `aggregate`, in the field order of `AggregateCommandProxy`.
    pub fn scan(&self, from: &ScanPosition, read_after: Timestamp) -> Document {
        let mut pipeline = Vec::new();
        if let ScanPosition::Id(last) = from {
            pipeline.push(doc! {"$sort": {"_id": 1}});
            // `$expr` compares across BSON types, so the bound holds for every `_id` type.
            pipeline.push(doc! {"$match": {"$expr": {"$gte": ["$_id", last]}}});
        }
        pipeline.push(doc! {"$addFields": {format!("{}._id", self.namespace): "$_id"}});
        pipeline.extend(self.view.iter().cloned());
        pipeline.extend(self.projection.iter().map(|projection| doc! {"$project": projection}));
        let mut command = doc! {"aggregate": &self.collection, "cursor": {}, "pipeline": pipeline};
        let read_concern = doc! {"level": "majority", "afterClusterTime": read_after};
        match from {
            ScanPosition::Id(_) => {
                command.extend(doc! {"hint": {"_id": 1}, "readConcern": read_concern});
            }
            ScanPosition::Natural(token) => {
                command.extend(doc! {"hint": {"$natural": 1}, "readConcern": read_concern, "$_requestResumeToken": true});
                if !token.is_empty() {
                    command.insert("$_startAt", token);
                }
            }
        }
        command
    }

    /// The change stream `aggregate` of an initial sync. Its cursor is opened with batch size 0
    /// so the command returns at once, however far back in the oplog it starts.
    pub fn change_stream(&self, start_at: Timestamp) -> Document {
        let pipeline = self.stream_pipeline(doc! {"startAtOperationTime": start_at}, false);
        doc! {"aggregate": &self.collection, "cursor": {"batchSize": 0.0}, "pipeline": pipeline}
    }

    /// The steady-state `aggregate` as the reference's driver writes it
    /// (`ChangeStreamAggregateOperationBuilder`). `indexed_fields` adds the projection of the
    /// `INDEXED_FIELDS` mode; `partition` is `(reader, readers)` when several readers share
    /// the stream, each taking the documents whose hashed `_id` falls to it.
    pub fn steady_stream(&self, start: Document, max_time: Duration, indexed_fields: bool, partition: Option<(i32, i32)>) -> Document {
        let mut pipeline = self.stream_pipeline(start, indexed_fields);
        if let Some((reader, readers)) = partition {
            let is_document_change = doc! {"$in": ["$operationType", ["insert", "update", "replace", "delete"]]};
            let hash = doc! {"$toHashedIndexKey": {"$_internalKeyStringValue": {"input": "$documentKey._id"}}};
            let is_mine = doc! {"$eq": [{"$abs": {"$mod": [hash, readers]}}, reader]};
            pipeline.insert(1, doc! {"$match": {"$expr": {"$cond": [is_document_change, is_mine, true]}}});
        }
        pipeline.push(doc! {"$changeStreamSplitLargeEvent": {}});
        let max_time = i64::try_from(max_time.as_millis()).unwrap_or(i64::MAX);
        let read_concern = doc! {"level": "majority"};
        doc! {"aggregate": &self.collection, "pipeline": pipeline, "cursor": {"batchSize": 0}, "maxTimeMS": max_time, "readConcern": read_concern}
    }

    fn stream_pipeline(&self, start: Document, indexed_fields: bool) -> Vec<Document> {
        let mut stage = doc! {"fullDocument": "updateLookup", "showMigrationEvents": true};
        if self.match_collection_uuid {
            stage.insert("matchCollectionUUIDForUpdateLookup", true);
        }
        stage.extend(start);
        let id = format!("fullDocument.{}._id", self.namespace);
        let mut pipeline = vec![doc! {"$changeStream": stage}, doc! {"$addFields": {id: "$fullDocument._id"}}];
        pipeline.extend(self.view.iter().filter_map(|stage| self.view_stage_on_full_document(stage)));
        pipeline.extend(self.stream_projection().filter(|_| indexed_fields).map(|projection| doc! {"$project": projection}));
        if !self.excluded_change_stream_fields.is_empty() {
            let excluded = self.excluded_change_stream_fields.iter();
            let excluded: Document = excluded.map(|field| (field.clone(), Bson::Int32(0))).collect();
            pipeline.push(doc! {"$project": excluded});
        }
        pipeline
    }

    /// The scan projection applied to `fullDocument`, with the event fields mongot reads
    /// (`Projection.forChangeStream`). `None` when the index needs whole documents or a view
    /// `$match` decides which ones it holds.
    pub fn stream_projection(&self) -> Option<Document> {
        const EVENT_FIELDS: [&str; 7] = ["operationType", "resumeToken", "ns", "documentKey", "clusterTime", "updateDescription", "to"];
        let scan = self.projection.as_ref().filter(|_| !self.view.iter().any(|stage| stage.contains_key("$match")))?;
        let mut projection: Document = scan.iter().map(|(path, included)| (format!("fullDocument.{path}"), included.clone())).collect();
        if scan.values().all(|included| *included == Bson::Int32(1)) {
            projection.extend(EVENT_FIELDS.map(|field| (field.to_owned(), Bson::Int32(1))));
        }
        Some(projection)
    }

    /// The `$sample` that measures how small projected documents are
    /// (`SamplingAggregateCommand`).
    pub fn sample(&self, projection: &Document) -> Document {
        let mut pipeline = vec![doc! {"$sample": {"size": 100}}];
        pipeline.extend(self.view.iter().cloned());
        pipeline.push(doc! {"$project": projection});
        doc! {"aggregate": &self.collection, "pipeline": pipeline, "cursor": {"batchSize": 100.0}, "readConcern": {"level": "local"}, "maxTimeMS": 30_000_i64}
    }

    /// For an update with a post-image: whether it changes anything the index uses.
    pub fn witnessed_update(&self, event: &Event) -> Option<bool> {
        (event.operation_type == "update" && event.full_document.is_some()).then(|| self.applies(event))
    }

    /// True when an update changes a path the index reads or stores
    /// (`ChangeStreams.updateDescriptionAppliesToIndex`). On a view every update can.
    fn applies(&self, event: &Event) -> bool {
        let (Some(used), Some(update), false) = (&self.used_paths, &event.update_description, self.is_view()) else {
            return true;
        };
        let truncated = update.truncated_arrays.iter().map(|array| &array.field);
        let mut changed = update.updated_fields.keys().chain(&update.removed_fields).chain(truncated);
        // A path into an array element stands for the array.
        let is_index = |part: &&str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        changed.any(|path| {
            let parts: Vec<&str> = path.split('.').collect();
            let kept = parts.iter().position(is_index).map_or(parts.len(), |index| index.max(1));
            let path = parts.iter().take(kept).copied().collect::<Vec<_>>().join(".");
            used.uses(&path)
        })
    }

    /// A view stage rewritten to act on `fullDocument` (`ViewPipeline.forChangeStream`). A
    /// `$match` cannot drop the event, so it sets a deleted flag in the metadata namespace.
    fn view_stage_on_full_document(&self, stage: &Document) -> Option<Document> {
        let (name, body) = stage.iter().next()?;
        let body = body.as_document()?;
        let on_full_document = |expression: &Bson| doc! {"$let": {"vars": {"CURRENT": "$fullDocument"}, "in": expression}};
        if name != "$match" {
            let fields = body.iter().map(|(field, value)| (format!("fullDocument.{field}"), on_full_document(value).into()));
            return Some(doc! {"$addFields": fields.collect::<Document>()});
        }
        let deleted = format!("fullDocument.{}.deleted", self.namespace);
        let unmatched = doc! {"$not": on_full_document(body.get("$expr")?)};
        let flag = doc! {"$cond": [format!("${deleted}"), true, unmatched]};
        Some(doc! {"$addFields": {deleted: flag}})
    }

    /// A scanned document as a change, without the metadata namespace.
    pub fn scanned(&self, mut document: Document) -> Change {
        self.take_metadata(&mut document);
        Change::Upsert(document)
    }

    /// The change an event makes, `None` for one that changes nothing here. An event that
    /// ends the stream is a failure (`BufferlessChangeStreamApplier.processBatch`).
    /// Classifies the updates of the source of a materialized view as the reference does.
    pub fn with_partial_updates(self, embedding: AutoEmbedding) -> Self {
        let view = self.is_view().then(|| embedding.dependencies(&self.view));
        Self { partial_updates: Some((embedding, view)), ..self }
    }

    /// Whether updates are classified for a materialized view.
    pub fn has_partial_updates(&self) -> bool {
        self.partial_updates.is_some()
    }

    /// Whether this is the source of an index on a view whose stages cannot be followed.
    pub fn has_unbounded_view(&self) -> bool {
        matches!(&self.partial_updates, Some((_, Some(view))) if !view.is_bounded())
    }

    /// Whether an event is not an update, or one that changes anything the index uses
    /// (`BufferlessChangeStreamApplier.processBatch`).
    pub fn is_applicable(&self, event: &Event) -> bool {
        event.operation_type != "update" || self.applies(event)
    }

    /// The documents of which an event behind the newest one needs the full write of a
    /// materialized view (`autoEmbedDocsRequiringFullUpdate`).
    pub fn requiring_full(&self, newest_first: &[Event]) -> HashSet<Vec<u8>> {
        let mut seen = HashSet::new();
        newest_first.iter().filter(|event| !seen.insert(event.key())).filter(|event| self.requires_full(event)).map(Event::key).collect()
    }

    /// Whether an event needs the full write of a materialized view, also when a newer event
    /// of its document is applied in its place (`eventRequiresAutoEmbedFullUpdate`).
    fn requires_full(&self, event: &Event) -> bool {
        let Some((embedding, view)) = &self.partial_updates else { return false };
        match event.operation_type.as_str() {
            "insert" | "replace" => true,
            "update" => embedding.requires_full(view.as_ref(), event.update_description.as_ref().map(UpdateDescription::paths).as_ref()),
            _ => false,
        }
    }

    /// The change of one event, with how it is written to a materialized view when that was
    /// decided. `requires_full` when an older event of its document in the batch does; the
    /// reference then applies an update that changes nothing the index uses too.
    pub fn change(&self, event: Event, requires_full: bool) -> Result<Option<(Change, Option<Write>)>, Failure> {
        let resync = |message: String| Err(Failure::Resync(Cause::own(STREAM_EVENT, &message)));
        let is_update = event.operation_type == "update";
        if !(is_update && requires_full) && self.witnessed_update(&event) == Some(false) {
            return Ok(None);
        }
        let delete = |id| (Change::Delete(id), None);
        match (event.operation_type.as_str(), event.to, event.full_document) {
            ("insert" | "update" | "replace", _, Some(mut document)) => Ok(if self.take_metadata(&mut document) {
                document.remove("_id").map(delete)
            } else if is_update && !document.contains_key("_id") {
                // As in the reference, an update whose document has no `_id` deletes its key.
                event.document_key.and_then(|mut key| key.remove("_id")).map(delete)
            } else if is_update {
                Some(self.update(document, event.update_description.as_ref(), requires_full))
            } else {
                let replaced = (event.operation_type == "replace").then(|| self.replaced()).flatten();
                Some((Change::Upsert(document), replaced))
            }),
            // An update whose document is gone by lookup time was deleted afterwards.
            ("insert" | "update" | "replace" | "delete", ..) => {
                let key = event.document_key.and_then(|mut key| key.remove("_id"));
                Ok(key.map(delete))
            }
            ("drop" | "dropDatabase", ..) => Err(Failure::Dropped),
            // Another collection was renamed over this one.
            ("rename", Some(to), _) if to.coll == self.collection => Err(Failure::Dropped),
            ("rename", ..) => resync("collection was renamed".to_owned()),
            ("invalidate", ..) => resync("witnessed invalidate event".to_owned()),
            (other, ..) => resync(format!("witnessed unknown change stream event: {other}")),
        }
    }

    /// An update, as a `$set` when the source is that of a materialized view and the update
    /// allows it.
    fn update(&self, document: Document, update: Option<&UpdateDescription>, requires_full: bool) -> (Change, Option<Write>) {
        let Some((embedding, view)) = &self.partial_updates else { return (Change::Upsert(document), None) };
        let write = if requires_full {
            let view = view.as_ref().map(|_| ViewDecision::IntraBatchPredecessorRequiresFull);
            Write::Full { fallback: Some(Fallback::IntraBatchPredecessorRequiresFull), view }
        } else {
            embedding.write(view.as_ref(), update.map(UpdateDescription::paths).as_ref(), &document)
        };
        let change = match &write {
            Write::Full { .. } => Change::Upsert(document),
            Write::Partial(paths) => Change::Partial(document, paths.clone()),
        };
        (change, Some(write))
    }

    /// How a replace is written to a materialized view. The reference counts it as a fallback
    /// from a `$set` only where an update could have been one (`shouldRecordReplaceEventAsPartialFallback`).
    fn replaced(&self) -> Option<Write> {
        let (_, view) = self.partial_updates.as_ref()?;
        view.as_ref().is_none_or(Dependencies::is_bounded).then_some(Write::Full { fallback: Some(Fallback::ReplaceEvent), view: None })
    }

    /// Why `change` turns an update into a delete, if it does (`changeStreamUpdateToDelete`).
    pub fn update_to_delete(&self, event: &Event) -> Option<UpdateToDelete> {
        if event.operation_type != "update" {
            return None;
        }
        let Some(document) = &event.full_document else {
            return Some(UpdateToDelete::MissingFullDocument);
        };
        let metadata = document.get_document(&self.namespace).ok();
        if metadata.is_some_and(|metadata| metadata.get_bool("deleted").unwrap_or(false)) {
            return None;
        }
        let has_id = document.contains_key("_id") || metadata.is_some_and(|metadata| metadata.contains_key("_id"));
        (!has_id).then_some(UpdateToDelete::MissingDocumentId)
    }

    /// Removes the metadata namespace, restores the source `_id` and returns the deleted flag.
    fn take_metadata(&self, document: &mut Document) -> bool {
        let Some(Bson::Document(mut metadata)) = document.remove(&self.namespace) else {
            return false;
        };
        if let Some(id) = metadata.remove("_id") {
            document.insert("_id", id);
        }
        metadata.get_bool("deleted").unwrap_or(false)
    }
}

/// The `$project` that limits a scan to the mapped top-level fields (`Projection.java`), or
/// to all but the fields that stored source excludes. `None` when the whole document is needed.
fn scan_projection(definition: &Document, namespace: &str) -> Option<Document> {
    let mappings = definition.get_document("mappings").ok()?;
    let fields = mappings.get_document("fields").ok()?;
    let dynamic = !matches!(mappings.get("dynamic"), None | Some(Bson::Boolean(false)));
    if dynamic || fields.is_empty() || fields.keys().any(|name| name.contains(['.', '$'])) {
        return None;
    }
    let indexed = |path: &&str| fields.contains_key(path.split('.').next().unwrap_or(path));
    // A map, because the reference sorts the paths.
    let paths: BTreeMap<&str, i32> = match definition.get("storedSource") {
        None | Some(Bson::Boolean(false)) => {
            let included = fields.keys().map(String::as_str).chain(["_id", namespace]);
            included.map(|path| (path, 1)).collect()
        }
        Some(Bson::Document(stored)) => {
            let excluded = stored.get_array("exclude").ok()?.iter().filter_map(Bson::as_str);
            excluded.filter(|path| !indexed(path)).map(|path| (path, 0)).collect()
        }
        Some(_) => return None,
    };
    let project = paths.into_iter().map(|(path, included)| (path.to_owned(), included.into()));
    let projection: Document = project.collect();
    (!projection.is_empty()).then_some(projection)
}

/// The paths an index uses, and how a changed path relates to one it uses.
#[derive(Clone, Debug, PartialEq)]
enum UsedPaths {
    /// A search index uses a path that holds, is or lies below a mapped one.
    Mapped(Vec<String>),
    /// A vector index uses a field and its ancestors (`VectorFieldDefinitionResolver.isUsed`).
    Fields(Vec<String>),
}

impl UsedPaths {
    fn uses(&self, path: &str) -> bool {
        match self {
            Self::Mapped(used) => used.iter().any(|used| related(path, used)),
            Self::Fields(used) => used.iter().any(|used| used == path || used.strip_prefix(path).is_some_and(|rest| rest.starts_with('.'))),
        }
    }
}

/// The mapped or indexed, and the stored paths of a definition, `None` when every path is used.
fn used_paths(definition: &Document) -> Option<UsedPaths> {
    fn mapped(mapping: &Document, prefix: &str, paths: &mut Vec<String>) -> bool {
        for (name, field) in mapping.get_document("fields").into_iter().flatten() {
            let path = format!("{prefix}{name}");
            let types = field.as_array().map_or_else(|| vec![field], |types| types.iter().collect());
            let nested = types.iter().filter_map(|field| field.as_document()).find(|field| field.contains_key("fields"));
            match nested {
                Some(nested) if types.len() == 1 && mapped(nested, &format!("{path}."), paths) => {}
                _ => paths.push(path),
            }
        }
        matches!(mapping.get("dynamic"), None | Some(Bson::Boolean(false)))
    }
    let mut paths = Vec::new();
    let stored = match definition.get("storedSource") {
        None | Some(Bson::Boolean(false)) => &[][..],
        Some(Bson::Document(stored)) => stored.get_array("include").ok()?.as_slice(),
        Some(_) => return None,
    };
    paths.extend(stored.iter().filter_map(Bson::as_str).map(str::to_owned));
    if let Ok(fields) = definition.get_array("fields") {
        let namespace = definition.get_document("indexNamespace").ok().into_iter();
        let indexed = fields.iter().filter_map(Bson::as_document).chain(namespace).filter_map(|field| field.get_str("path").ok());
        paths.extend(indexed.map(str::to_owned));
        return Some(UsedPaths::Fields(paths));
    }
    mapped(definition.get_document("mappings").ok()?, "", &mut paths).then_some(UsedPaths::Mapped(paths))
}

fn related(a: &str, b: &str) -> bool {
    let below = |path: &str, ancestor: &str| path.strip_prefix(ancestor).is_some_and(|rest| rest.starts_with('.'));
    a == b || below(a, b) || below(b, a)
}

/// The cluster time in a change stream resume token (`ResumeTokenUtils`): after the KeyString
/// type byte `0x82` come the seconds and the increment, big-endian.
pub fn token_time(token: &Document) -> Option<Timestamp> {
    let data = token.get_str("_data").ok()?;
    let hex = |range| u32::from_str_radix(data.get(range)?, 16).ok();
    (data.get(..2)? == "82").then_some(())?;
    Some(Timestamp { time: hex(2..10)?, increment: hex(10..18)? })
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
