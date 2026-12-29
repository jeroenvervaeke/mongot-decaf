//! Shows, every hour, how many documents the source collection of each index has next to how many
//! the index has (`SourceCollectionCountUpdater`), so that indexes that miss documents stand out.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::SyncSource;
use super::mongod::{Failure, Mongod};
use crate::live::LiveIndex;
use crate::metrics::Counter;

const FIRST_DELAY: Duration = Duration::from_secs(5 * 60);
const PERIOD: Duration = Duration::from_secs(60 * 60);
const UPDATER: &str = "com.xgen.mongot.replication.mongodb.common.SourceCollectionCountUpdater";

/// Updates the counts of the indexes that `live` gives, from five minutes after the start on.
pub async fn watch(mut source: SyncSource, live: impl Fn() -> Vec<Arc<LiveIndex>>) {
    let failed = crate::metrics::counter("sourceCollectionCountUpdaterError", &[]);
    if !enabled() {
        return;
    }
    tokio::time::sleep(FIRST_DELAY).await;
    loop {
        update(&source.member().await.sync, &live(), &failed).await;
        tokio::time::sleep(PERIOD).await;
    }
}

/// Whether the updater runs: the feature flag `forceDisableSourceCollectionCountUpdater` stops it.
fn enabled() -> bool {
    let disabled = crate::overrides::feature_flag("forceDisableSourceCollectionCountUpdater") == Some(true);
    if disabled {
        crate::info!(UPDATER, "Not starting SourceCollectionCountUpdater because forceDisableSourceCollectionCountUpdater is enabled.");
    }
    !disabled
}

/// Reads the count of the collection of every index whose documents are one per document of its
/// collection, each collection once, and the count of the index right after it.
async fn update(mongod: &Mongod, indexes: &[Arc<LiveIndex>], failed: &Counter) {
    let mut counts: HashMap<(&str, &str), Option<u64>> = HashMap::new();
    for index in indexes {
        let identity = &index.stored.identity;
        let Some(comparable) = is_comparable(index) else {
            index.meters.set_source_counts(None);
            failed.inc();
            continue;
        };
        let namespace = (identity.database.as_str(), identity.collection.as_str());
        let count = match counts.get(&namespace) {
            Some(count) => *count,
            None if comparable => {
                let count = count(mongod, namespace).await.inspect_err(|_| failed.inc()).ok();
                *counts.entry(namespace).or_insert(count)
            }
            None => None,
        };
        index.meters.set_source_counts(count.map(|collection| (collection, index.num_docs())));
    }
}

/// Whether the index holds one document per document of its collection (`isCountComparable`):
/// not an auto-embedding index, nor one on a view that is gone or has a `$match`. `None` for a
/// view without its pipeline.
fn is_comparable(index: &LiveIndex) -> Option<bool> {
    match &index.stored.identity.view {
        _ if index.embedding.is_some() => Some(false),
        None => Some(true),
        Some(view) if !view.exists => Some(false),
        Some(view) => Some(!view.effective_pipeline.as_ref()?.iter().any(|stage| stage.contains_key("$match"))),
    }
}

#[derive(Deserialize)]
struct Stats {
    count: i64,
}

/// The fast count of a collection from `collStats` (`CollectionStatsMongoClient`).
async fn count(mongod: &Mongod, (database, collection): (&str, &str)) -> Result<u64, Failure> {
    let stats: Stats = mongod.run(database, bson::doc! {"collStats": collection}, None).await?;
    u64::try_from(stats.count).map_err(|_| Failure::malformed_reply())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use bson::Document;

    use super::*;
    use crate::fake_mongod::{self, hello};

    struct Collection;

    impl fake_mongod::Answer for Collection {
        async fn answer(&self, command: Document, address: SocketAddr) -> Document {
            match command.keys().next().map(String::as_str) {
                Some("collStats") => bson::doc! {"ns": "test.movies", "count": 7, "ok": 1},
                _ => hello(address),
            }
        }
    }

    #[tokio::test]
    async fn an_index_shows_the_count_of_its_collection_next_to_its_own() {
        let mongod = Mongod::new(fake_mongod::client(fake_mongod::start(Arc::new(Collection)).await, 1));
        let index = crate::replication::index_with(bson::oid::ObjectId::from_bytes([3; 12]));
        let failed = crate::metrics::counter("test.sourceCollectionCountUpdaterError", &[]);
        update(&mongod, std::slice::from_ref(&index), &failed).await;
        let text = crate::metrics::render();
        let tags = "{generationId_logString=\"030303030303030303030303-f6-u0-a0\",indexId_logString=\"030303030303030303030303\"}";
        assert!(text.contains(&format!("mongot_index_stats_indexing_sourceCollectionDocCount{tags} 7.0")), "{text}");
        assert!(text.contains(&format!("mongot_index_stats_indexing_sourceCollectionCheckIndexedDocCount{tags} 0.0")));
        assert_eq!(failed.get(), 0);
    }
}
