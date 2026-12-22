//! The config monitor: every second it reads the catalog and makes the live indexes follow it
//! (`CommunityConfigUpdater`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use bson::oid::ObjectId;
use bson::{Document, doc};
use mongodb::results::CollectionSpecification;

use super::{Indexes, Unreadable};
use crate::metrics::metadata::timed;
use crate::model::{CatalogEntry, IndexKey};
use crate::mongod::MetadataClients;
use crate::replication::SyncSource;
use crate::store::{MetadataError, Store, Stored, by_id};
use crate::stored::{Lineage, StoredDefinition, UnknownFields};
use crate::topology::Topology;
use crate::view::View;

const PERIOD: Duration = Duration::from_secs(1);
const LOGGER: &str = "com.xgen.mongot.config.provider.community.CommunityConfigUpdater";

/// Follows the catalog until the task is aborted.
pub async fn run(indexes: Arc<Indexes>, store: Store, topology: Arc<Topology>, metadata: SyncSource<MetadataClients>) {
    every!(PERIOD, topology, LOGGER, update(&indexes, &store, &metadata))
}

/// Nothing is applied after a failed catalog read: every index would look deleted.
async fn update(indexes: &Indexes, store: &Store, metadata: &SyncSource<MetadataClients>) -> Stored<()> {
    let mut entries = store.catalog_of(None).await?;
    match update_views(indexes, store, metadata).await {
        Ok(false) => {}
        Ok(true) => entries = store.catalog_of(None).await?,
        Err(e) => crate::warn!(LOGGER, "Unexpected error when updating view definitions, skipping", "error" => e.to_string()),
    }
    let (mut desired, mut unreadable) = (Vec::new(), Vec::new());
    for entry in entries {
        match StoredDefinition::parse(&entry.definition, UnknownFields::Reject) {
            Ok(stored) => desired.push((entry, stored)),
            Err(e) => {
                // This runs every second, so the warning comes only when an entry turns unreadable.
                if !indexes.unreadable().iter().any(|known| known.0.index_id == entry.index_id) {
                    crate::warn!(LOGGER, "Index definition in Authoritative Index Catalog is unparsable; keeping local index as unreadable", "indexId" => entry.index_id.to_hex(), "indexName" => entry.key.index_name, "parseError" => e.to_string());
                }
                let kind = Lineage::read(&entry.definition).ok().map(|lineage| lineage.kind);
                unreadable.push(Unreadable(entry, kind, e.to_string()));
            }
        }
    }
    // `Invariants.validateImmutableNamespace`: an index never moves to another database.
    let live = indexes.generations();
    let moved = desired.iter().filter_map(|(entry, stored)| {
        let (main, _) = live.iter().find(|(main, _)| main.entry.index_id == entry.index_id)?;
        let (was, now, id) = (&main.stored.identity.database, &stored.identity.database, entry.index_id);
        (was != now).then(|| (id.to_hex(), format!("Index {id} originally had database {was} but now has {now}")))
    });
    let (ids, changes): (Vec<String>, Vec<String>) = moved.unzip();
    if !ids.is_empty() {
        let message = format!(
            "The following indexes had modified namespaces in their index definitions: {}.  {}",
            ids.join(", "),
            changes.join(".  ")
        );
        crate::error!("com.xgen.mongot.config.manager.DesiredConfigStateUpdater", "Supplied configuration violated invariant, not updating", "exceptionMessage" => message);
        return Ok(());
    }
    indexes.apply(desired, unreadable);
    Ok(())
}

/// Writes the changed views of the served indexes to the catalog (`updateIndexesWithViews`).
/// Returns whether there was anything to write.
async fn update_views(indexes: &Indexes, store: &Store, metadata: &SyncSource<MetadataClients>) -> Stored<bool> {
    let clients = metadata.now().ok_or_else(|| MetadataError::unavailable("resolve collection infos"))?;
    let unreadable: HashSet<ObjectId> = indexes.unreadable().iter().map(|unreadable| unreadable.0.index_id).collect();
    let generations = indexes.generations();
    let served: Vec<(&CatalogEntry, &StoredDefinition)> = generations.iter().map(|(main, _)| (&main.entry, &main.stored)).collect();
    let mut collections = HashMap::new();
    let with_views = served.iter().filter(|(entry, stored)| stored.identity.view.is_some() && !unreadable.contains(&entry.index_id));
    for (_, stored) in with_views {
        let database = &stored.identity.database;
        if !collections.contains_key(database) {
            collections.insert(database.clone(), crate::mongod::collections(&clients.collections, database).await?);
        }
    }
    let writes = view_writes(&served, &unreadable, &collections);
    for write in &writes {
        match write {
            ViewWrite::Update(key, definition) => {
                let update = store.catalog.update_one(by_id(key)?, doc! {"$set": {"definition": definition}});
                timed("indexCatalog", "updateOne", update).await?;
            }
            ViewWrite::Delete(key, index_id, reason) => {
                crate::error!(LOGGER, "Dropping index from catalog", "indexId" => index_id.to_hex(), "reason" => reason);
                timed("indexCatalog", "delete", store.catalog.delete_one(by_id(key)?)).await?;
            }
        }
    }
    Ok(!writes.is_empty())
}

/// A catalog write for a view that mongod no longer has as the index serves it.
#[derive(Debug, PartialEq)]
enum ViewWrite {
    /// The served definition with the view as it is now, over the row with this `_id`.
    Update(IndexKey, Document),
    /// The view is gone or cannot be replicated: the row goes, with the reason.
    Delete(IndexKey, ObjectId, String),
}

/// Compares the view of every served index, except the unreadable ones, with the view in
/// `collections` by database. Like the reference this writes the served definition, so an
/// `updateSearchIndex` that is not served yet is undone (fault 3 in docs/java-mongot-bugs.md).
fn view_writes(
    served: &[(&CatalogEntry, &StoredDefinition)],
    unreadable: &HashSet<ObjectId>,
    collections: &HashMap<String, Vec<CollectionSpecification>>,
) -> Vec<ViewWrite> {
    let readable = served.iter().filter(|(entry, _)| !unreadable.contains(&entry.index_id));
    let changed = readable.filter_map(|(entry, stored)| {
        let identity = &stored.identity;
        let view = identity.view.as_ref()?;
        let known = collections.get(&identity.database).map(Vec::as_slice).unwrap_or_default();
        let now = View::resolve(&view.name, identity.collection_uuid, known);
        (now != *view).then_some((entry, now))
    });
    let write = |(entry, now): (&&CatalogEntry, View)| match now.validate() {
        Err(e) => ViewWrite::Delete(entry.key.clone(), entry.index_id, e.to_string()),
        Ok(()) => {
            let mut definition = entry.definition.clone();
            definition.insert("view", now.to_document());
            ViewWrite::Update(entry.key.clone(), definition)
        }
    };
    changed.map(write).collect()
}

#[cfg(test)]
mod tests {
    use bson::Uuid;

    use super::*;

    const SOURCE: &str = "c0ffee00-0000-4000-8000-000000000001";

    /// A served index on the view `tagged` that adds `tag: <tag>`, mapping `field`.
    fn served(tag: &str, field: &str) -> (CatalogEntry, StoredDefinition) {
        let (index_id, collection_uuid) = (ObjectId::new(), Uuid::parse_str(SOURCE).unwrap());
        let definition = doc! {
            "indexID": index_id, "name": "default", "database": "test", "lastObservedCollectionName": "movies",
            "collectionUUID": collection_uuid, "view": {"name": "tagged", "exists": true, "effectivePipeline": [{"$addFields": {"tag": tag}}]},
            "mappings": {"dynamic": false, "fields": {field: {"type": "string"}}}, "definitionVersion": 0_i64,
            "definitionVersionCreatedAt": "2024-01-02T03:04:05Z",
        };
        let stored = StoredDefinition::parse(&definition, UnknownFields::Reject).unwrap();
        let key = IndexKey { collection_uuid, index_name: "default".into() };
        (CatalogEntry { key, index_id, definition, customer_definition: None, schema_version: 1 }, stored)
    }

    /// The collections of `test`: `movies` and the view `tagged` on it that adds `tag: real`.
    fn collections() -> HashMap<String, Vec<CollectionSpecification>> {
        let movies = doc! {"name": "movies", "type": "collection", "options": {}, "info": {"readOnly": false, "uuid": Uuid::parse_str(SOURCE).unwrap()}};
        let tagged = doc! {"name": "tagged", "type": "view", "options": {"viewOn": "movies", "pipeline": [{"$addFields": {"tag": "real"}}]}, "info": {"readOnly": true}};
        let specs = [movies, tagged].into_iter().map(|spec| bson::deserialize_from_document(spec).unwrap()).collect();
        HashMap::from([("test".to_owned(), specs)])
    }

    #[test]
    fn a_changed_view_is_written_with_the_served_definition() {
        // The server serves `a`: a row with a newer definition that is not served yet is overwritten.
        let (entry, stored) = served("old", "a");
        let writes = view_writes(&[(&entry, &stored)], &HashSet::new(), &collections());
        let mut expected = entry.definition.clone();
        expected.insert("view", doc! {"name": "tagged", "exists": true, "effectivePipeline": [{"$addFields": {"tag": "real"}}]});
        assert_eq!(writes, [ViewWrite::Update(entry.key.clone(), expected)]);
    }

    #[test]
    fn an_unreadable_index_is_left_alone() {
        let (entry, stored) = served("old", "a");
        let unreadable = HashSet::from([entry.index_id]);
        assert_eq!(view_writes(&[(&entry, &stored)], &unreadable, &collections()), []);
    }

    #[test]
    fn an_unchanged_view_is_not_written() {
        let (entry, stored) = served("real", "a");
        assert_eq!(view_writes(&[(&entry, &stored)], &HashSet::new(), &collections()), []);
    }

    #[test]
    fn an_index_whose_view_is_gone_is_deleted() {
        let (entry, stored) = served("old", "a");
        let writes = view_writes(&[(&entry, &stored)], &HashSet::new(), &HashMap::new());
        let reason = "Cannot create or update index as the view 'tagged' was deleted or its source collection has changed";
        assert_eq!(writes, [ViewWrite::Delete(entry.key.clone(), entry.index_id, reason.to_owned())]);
    }
}
