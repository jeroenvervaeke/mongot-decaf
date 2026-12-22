//! `updateSearchIndex` and `dropSearchIndex` (`AicUpdateSearchIndexCommand`,
//! `AicDropSearchIndexCommand`), and the uniqueness rules of the catalog (`Invariants`).

use std::collections::HashMap;

use bson::doc;

use super::request::{Request, Target, Update};
use super::{BAD_VALUE, Failure, INDEX_NOT_FOUND, INVALID_INDEX_SPECIFICATION_OPTION, Outcome, rejected};
use crate::app::App;
use crate::bsonx::Context;
use crate::definition::{self, Stage};
use crate::errors::COMMAND_FAILED;
use crate::metrics::metadata::timed;
use crate::model::CatalogEntry;
use crate::store::{MetadataError, by_id, row};
use crate::stored::Lineage;

pub async fn update(app: &App, request: &Request, target: &Target, update: Update) -> Outcome {
    let found = find(app, request, target).await?.pop();
    let mut entry = found.ok_or_else(|| not_found(request, target))?;
    let old = Lineage::read(&entry.definition).map_err(|e| {
        let message = format!(
            "Index definition is stored in an unrecognized format and cannot be updated. Drop \
             and recreate the index if needed. Parse error: {e}"
        );
        Failure(COMMAND_FAILED, message)
    })?;
    let kind = update.kind.unwrap_or(old.kind);
    let bad_value = |message: String| Failure(BAD_VALUE, message);
    // Unlike create, update rejects definition fields it does not know, but as the reference
    // only after every error in the fields it does know.
    let (root, user) = (Context::root(), &update.definition);
    let open = definition::parse(kind, user, &root);
    let definition = open.and_then(|_| definition::parse_closed(kind, user, &root));
    let definition = definition.map_err(|e| bad_value(e.to_string()))?;
    if kind != old.kind {
        let message = "An index's type cannot be changed".to_owned();
        return Err(Failure(INVALID_INDEX_SPECIFICATION_OPTION, message));
    }
    let embedded =
        |field: &bson::Bson| field.as_document().is_some_and(|field| field.get_str("type").is_ok_and(|kind| kind == "autoEmbed"));
    let was_embedded = entry.definition.get_array("fields").is_ok_and(|fields| fields.iter().any(embedded));
    if was_embedded && definition.auto_embedding().is_none() {
        let message = "For a vector search index definition, you cannot convert a type:autoEmbed to a type:vector";
        return Err(bad_value(message.to_owned()));
    }
    match rejected(app, [(entry.key.index_name.as_str(), &definition)].into_iter()) {
        Some((Stage::Shape, message)) => return Err(bad_value(message)),
        Some((_, message)) => return Err(Failure(COMMAND_FAILED, message)),
        None => {}
    }
    let version = old.definition_version.map_or(1, |version| version + 1);
    let namespace = (request.db.as_str(), request.collection.as_str());
    entry.definition = old.next(&entry, namespace, version, &definition);
    entry.customer_definition = Some(update.definition);
    let catalog = app.store.readable_catalog().await?;
    let others = catalog.iter().filter(|other| other.index_id != entry.index_id);
    check_unique(others.chain([&entry]))?;
    let replaced = timed("indexCatalog", "replace", app.store.catalog.replace_one(by_id(&entry.key)?, row(&entry)?)).await;
    replaced.map_err(MetadataError::from)?;
    Ok(doc! {"ok": 1})
}

pub async fn drop(app: &App, request: &Request, target: &Target) -> Outcome {
    let entries = find(app, request, target).await?;
    if entries.is_empty() {
        return Err(not_found(request, target));
    }
    for entry in entries {
        let deleted = timed("indexCatalog", "delete", app.store.catalog.delete_one(by_id(&entry.key)?)).await;
        deleted.map_err(MetadataError::from)?;
    }
    Ok(doc! {"ok": 1})
}

async fn find(app: &App, request: &Request, target: &Target) -> Result<Vec<CatalogEntry>, Failure> {
    let mut entries = app.store.catalog_of(Some(request.collection_uuid)).await?;
    entries.retain(|entry| target.matches(entry));
    Ok(entries)
}

fn not_found(request: &Request, target: &Target) -> Failure {
    let namespace = request.namespace();
    Failure(INDEX_NOT_FOUND, format!("No index with {target} exists in namespace {namespace}"))
}

/// Fails when two indexes share an id, or a name on the same collection. Ids are checked
/// first, and the error names the first index of every group.
pub fn check_unique<'a>(entries: impl Iterator<Item = &'a CatalogEntry>) -> Result<(), Failure> {
    let (mut by_id, mut by_name) = (HashMap::new(), HashMap::new());
    for entry in entries {
        let id = entry.index_id.to_hex();
        by_id.entry(entry.index_id).or_insert_with(Vec::new).push(id.clone());
        by_name.entry((entry.database(), &entry.key)).or_insert_with(Vec::new).push(id);
    }
    let (by_id, by_name) = (firsts_of_groups(by_id), firsts_of_groups(by_name));
    let message = match (by_id.is_empty(), by_name.is_empty()) {
        (true, true) => return Ok(()),
        (false, _) => format!("indexes had duplicate ids: {by_id}"),
        (true, false) => format!("duplicate index names for the same collection: {by_name}"),
    };
    Err(Failure(COMMAND_FAILED, message))
}

/// The first id of every group of more than one, joined with commas.
fn firsts_of_groups<K>(groups: HashMap<K, Vec<String>>) -> String {
    let duplicated = groups.into_values().filter(|group| group.len() > 1);
    let mut firsts: Vec<String> = duplicated.filter_map(|group| group.into_iter().next()).collect();
    firsts.sort_unstable();
    firsts.join(", ")
}
