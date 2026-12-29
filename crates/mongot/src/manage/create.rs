//! `createSearchIndexes` (`AicCreateSearchIndexesCommand`).

use std::collections::HashMap;

use bson::oid::ObjectId;
use bson::{Document, doc};

use super::request::{NewIndex, Request};
use super::update::check_unique;
use super::{BAD_VALUE, Failure, INDEX_ALREADY_EXISTS, Outcome, rejected};
use crate::app::App;
use crate::definition::{IndexDefinition, Stage};
use crate::errors::{COMMAND_FAILED, error_body};
use crate::metrics::metadata::timed;
use crate::model::{CatalogEntry, IndexKey};
use crate::mongod::describe;
use crate::store::{is_duplicate_key, row};
use crate::stored::{Lineage, StoredDefinition, UnknownFields};
use crate::view::View;

pub async fn run(app: &App, request: &Request, indexes: Vec<(NewIndex, IndexDefinition)>) -> Outcome {
    let mut lineage = Lineage::default();
    if let Some(view) = &request.view {
        let pipeline = view.effective_pipeline.clone().unwrap_or_default();
        let view = View::existing(&view.name, pipeline);
        view.validate().map_err(|e| Failure(BAD_VALUE, e.to_string()))?;
        lineage.view = Some(view);
    }
    match rejected(app, indexes.iter().map(|(index, definition)| (index.name.as_deref().unwrap_or("default"), definition))) {
        // The reference lets this one escape the command, so the reply has no code.
        Some((Stage::Construction, message)) => return Ok(error_body(&message)),
        Some((Stage::Shape, message)) => return Err(Failure(BAD_VALUE, message)),
        Some((Stage::References, message)) => return Err(Failure(COMMAND_FAILED, message)),
        None => {}
    }
    let namespace = (request.db.as_str(), request.collection.as_str());
    let uuid = request.collection_uuid;
    let entry = |(index, definition): (NewIndex, IndexDefinition)| {
        let index_name = index.name.unwrap_or_else(|| "default".to_owned());
        let mut entry = CatalogEntry {
            key: IndexKey { collection_uuid: uuid, index_name },
            index_id: ObjectId::new(),
            schema_version: 1,
            definition: Document::new(),
            customer_definition: Some(index.definition),
        };
        entry.definition = lineage.next(&entry, namespace, 0, &definition);
        (entry, definition)
    };
    let new: Vec<(CatalogEntry, IndexDefinition)> = indexes.into_iter().map(entry).collect();

    // The whole request is checked against the catalog before anything is written.
    let mut existing = HashMap::new();
    for entry in app.store.catalog_of(Some(uuid)).await? {
        existing.insert(entry.key.clone(), entry);
    }
    let mut missing = Vec::new();
    for (entry, definition) in &new {
        match existing.get(&entry.key) {
            Some(existing) => check_equivalent(existing, definition)?,
            None => missing.push((entry, definition)),
        }
    }
    let catalog = app.store.readable_catalog().await?;
    check_unique(catalog.iter().chain(missing.iter().map(|(entry, _)| *entry)))?;

    for (entry, definition) in missing {
        let Err(error) = timed("indexCatalog", "insert", app.store.catalog.insert_one(row(entry)?)).await else {
            continue;
        };
        if is_duplicate_key(&error) {
            // Another create won the race; that is fine when it made the same index.
            let rows = app.store.catalog_of(Some(uuid)).await?;
            if let Some(winner) = rows.into_iter().find(|row| row.key == entry.key) {
                check_equivalent(&winner, definition)?;
                existing.insert(winner.key.clone(), winner);
                continue;
            }
        }
        let name = &entry.key.index_name;
        let message = format!("Error creating index '{name}': {}", describe(&error));
        return Err(Failure(COMMAND_FAILED, message));
    }
    let created = |(entry, _): &(CatalogEntry, _)| {
        let id = existing.get(&entry.key).map_or(entry.index_id, |e| e.index_id);
        doc! {"id": id.to_hex(), "name": &entry.key.index_name}
    };
    let created: Vec<Document> = new.iter().map(created).collect();
    Ok(doc! {"ok": 1, "indexesCreated": created})
}

/// Creating an index that exists is only accepted when the definitions are equivalent.
fn check_equivalent(existing: &CatalogEntry, new: &IndexDefinition) -> Result<(), Failure> {
    let (name, id) = (&existing.key.index_name, existing.index_id);
    let message = match StoredDefinition::parse(&existing.definition, UnknownFields::Reject) {
        Ok(stored) if stored.definition.is_equivalent(new) => return Ok(()),
        Ok(_) => format!("Index {name} already exists with a different definition. Drop it first if needed."),
        Err(_) => format!(
            "Index {name} already exists (id {id}) with a definition this mongot cannot read. \
             Update it, or drop it first if needed."
        ),
    };
    Err(Failure(INDEX_ALREADY_EXISTS, message))
}
