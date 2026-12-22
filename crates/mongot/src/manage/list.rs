//! `$listSearchIndexes` (`AicListSearchIndexesCommand`).

use std::collections::HashMap;

use bson::doc;
use bson::oid::ObjectId;

use super::request::{Request, Target};
use super::{Failure, INDEX_INFORMATION_TOO_LARGE, Outcome, status};
use crate::app::App;
use crate::model::StatsRow;
use crate::store::{CATALOG, DATABASE, MetadataError, row, rows};

const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

pub async fn run(app: &App, request: &Request, target: &Target) -> Outcome {
    let testing = app.config.list_all_indexes_for_testing;
    // The testing flag makes the catalog's own namespace list every index.
    let everything = testing && request.db == DATABASE && request.collection == CATALOG;
    let mut entries = app.store.catalog_of((!everything).then_some(request.collection_uuid)).await?;
    entries.retain(|entry| everything || target.matches(entry));
    let servers = app.store.active_servers().await?;
    let host_names: HashMap<ObjectId, &str> = servers.iter().map(|s| (s.id, s.server_name.as_str())).collect();
    let serving = app.indexes.generations();
    let num_docs = |id| {
        let (main, _) = serving.iter().find(|(main, _)| main.entry.index_id == id).filter(|_| testing)?;
        i64::try_from(main.engine.read().ok()?.num_docs()).ok()
    };
    let mut batch = Vec::new();
    for entry in &entries {
        let stats: Vec<StatsRow> = rows(&app.store.stats, doc! {"_id.indexId": entry.index_id}).await?;
        let hosts = stats.into_iter().filter_map(|row| Some((*host_names.get(&row.key.server_id)?, row)));
        batch.push(row(&status::listed(entry, hosts.collect(), num_docs(entry.index_id)))?);
    }
    let namespace = format!("{}.{}", request.db, request.collection);
    let reply = doc! {"ok": 1, "cursor": {"id": 0, "ns": namespace, "firstBatch": batch}};
    if bson::serialize_to_vec(&reply).map_err(MetadataError::from)?.len() > MAX_REPLY_BYTES {
        let message = "The requested indexes are too large. Try narrowing your filter.";
        return Err(Failure(INDEX_INFORMATION_TOO_LARGE, message.to_owned()));
    }
    Ok(reply)
}
