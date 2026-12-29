//! The configuration of replication, for indexes and for materialized views.

use std::time::Duration;

use bson::oid::ObjectId;

use crate::config::{Config, Positive};
use crate::metrics::replication::Filled;

/// `MongoDbReplicationConfig` and `AutoEmbeddingMaterializedViewConfig`, as far as they have an
/// effect here.
#[derive(Debug, Clone)]
pub struct Settings {
    pub filled: Filled,
    pub natural_order_scan: bool,
    pub commit_interval: Duration,
    pub pause_all_initial_syncs: bool,
    pub paused_index_ids: Vec<ObjectId>,
    pub concurrent_initial_syncs: usize,
    /// How many indexes may read their change stream at the same time.
    pub concurrent_change_streams: usize,
    /// How many synonym collections may be read at the same time.
    pub concurrent_synonym_syncs: usize,
    pub excluded_change_stream_fields: Vec<String>,
    /// The `maxTimeMS` of the steady-state change stream aggregate.
    pub change_stream_max_time: Duration,
    /// How long one change stream cursor is used.
    pub change_stream_cursor_max_time: Duration,
    /// The longest wait before retrying a request that mongod's ingress rate limiter refused.
    pub rate_limit_backoff: Duration,
    /// The most fields one index may hold.
    pub field_limit: Option<usize>,
    /// How many batches of materialized views may be written at the same time
    /// (`numIndexingThreads`). Indexes have none: they index on the engine's indexing threads.
    pub indexing_threads: Option<usize>,
    /// How many batches of change stream events may be decoded at the same time.
    pub decoding_threads: usize,
    /// How many change streams of auto-embedding indexes may fetch at the same time
    /// (`maxInFlightEmbeddingGetMores`).
    pub embedding_get_mores: usize,
    /// The `batchSize` of every `getMore` on a change stream.
    pub get_more_batch_size: Option<i32>,
}

impl Settings {
    #[cfg(test)]
    pub fn of_tests() -> Self {
        Self {
            filled: Filled::Indexes,
            natural_order_scan: true,
            commit_interval: Duration::from_secs(60),
            pause_all_initial_syncs: false,
            paused_index_ids: Vec::new(),
            concurrent_initial_syncs: 1,
            concurrent_change_streams: 1,
            concurrent_synonym_syncs: 1,
            excluded_change_stream_fields: Vec::new(),
            change_stream_max_time: Duration::from_secs(1),
            change_stream_cursor_max_time: Duration::from_secs(1800),
            rate_limit_backoff: Duration::from_millis(100),
            field_limit: None,
            indexing_threads: None,
            decoding_threads: 64,
            embedding_get_mores: 64,
            get_more_batch_size: None,
        }
    }

    pub fn of_indexes(config: &Config) -> Self {
        let advanced = &config.advanced_configs;
        let mongodb = &advanced.replication.mongodb;
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        let concurrent_change_streams = count(&mongodb.num_concurrent_change_streams).unwrap_or(2 * cpus);
        Self {
            filled: Filled::Indexes,
            natural_order_scan: advanced.replication.initial_sync.bufferless.enable_natural_order_scan,
            commit_interval: millis(&config.durability.commit_interval_ms, 60_000),
            pause_all_initial_syncs: mongodb.pause_all_initial_syncs,
            paused_index_ids: mongodb.pause_initial_sync_on_index_ids.iter().map(|id| id.0).collect(),
            concurrent_initial_syncs: count(&mongodb.num_concurrent_initial_syncs).unwrap_or(cpus.min(2)),
            concurrent_change_streams,
            concurrent_synonym_syncs: count(&mongodb.num_concurrent_synonym_syncs).unwrap_or(2),
            excluded_change_stream_fields: mongodb.excluded_change_stream_fields.clone(),
            change_stream_max_time: millis(&mongodb.change_stream_max_time_ms, 1000),
            change_stream_cursor_max_time: seconds(&mongodb.change_stream_cursor_max_time_sec, 1800),
            rate_limit_backoff: Duration::from_millis(100),
            field_limit: advanced.indexing.lucene.field_limit.as_ref().and_then(|limit| usize::try_from(limit.0).ok()),
            indexing_threads: None,
            decoding_threads: count(&mongodb.num_change_stream_decoding_threads).unwrap_or((cpus / 2).max(1)),
            embedding_get_mores: (concurrent_change_streams / 4).max(1),
            get_more_batch_size: None,
        }
    }

    /// The connections that initial syncs, synonyms, the refresh of sessions and the choice of a
    /// change stream mode need together (`MongoDbReplicationManager.getSyncMaxConnections`).
    /// Change streams have their own, so that they never keep an initial sync from its turn.
    pub fn sync_connections(&self) -> usize {
        2 * self.concurrent_initial_syncs + self.concurrent_synonym_syncs + 2
    }

    pub fn of_views(config: &Config) -> Self {
        let view = &config.advanced_configs.auto_embedding.materialized_view;
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        let of_indexes = count(&config.advanced_configs.replication.mongodb.num_concurrent_initial_syncs);
        let concurrent = count(&view.num_concurrent_initial_syncs).or(of_indexes.map(|all| (all / 2).max(1)));
        let concurrent_change_streams = count(&view.num_concurrent_change_streams).unwrap_or(2 * cpus);
        Self {
            filled: Filled::Views,
            natural_order_scan: false,
            concurrent_initial_syncs: concurrent.unwrap_or(1),
            concurrent_change_streams,
            concurrent_synonym_syncs: 0,
            change_stream_max_time: millis(&view.change_stream_max_time_ms, 1000),
            change_stream_cursor_max_time: seconds(&view.change_stream_cursor_max_time_sec, 1800),
            rate_limit_backoff: millis(&view.request_rate_limit_backoff_ms, 100),
            field_limit: None,
            indexing_threads: Some(count(&view.num_indexing_threads).unwrap_or(cpus)),
            decoding_threads: count(&view.num_change_stream_decoding_threads).unwrap_or((cpus / 2).max(1)),
            embedding_get_mores: count(&view.max_in_flight_embedding_get_mores).unwrap_or((concurrent_change_streams / 4).max(1)),
            get_more_batch_size: view.embedding_get_more_batch_size.as_ref().map(|size| size.0),
            ..Self::of_indexes(config)
        }
    }
}

fn count(value: &Option<Positive>) -> Option<usize> {
    usize::try_from(value.as_ref()?.0).ok()
}

fn millis(value: &Option<Positive>, default: u32) -> Duration {
    Duration::from_millis(value.as_ref().map_or(default, |value| value.0.unsigned_abs()).into())
}

fn seconds(value: &Option<Positive>, default: u32) -> Duration {
    Duration::from_secs(value.as_ref().map_or(default, |value| value.0.unsigned_abs()).into())
}

#[cfg(test)]
mod tests {
    use bson::{Document, doc};

    use super::*;

    /// The settings for indexes and for views, with these sections in `advancedConfigs`.
    fn settings(replication: Document, views: Document) -> [Settings; 2] {
        let config = doc! {
            "syncSource": {"replicaSet": {"hostAndPort": ["a:1"], "scramAuth": {"username": "u", "passwordFile": "/p"}}},
            "storage": {"dataPath": "/data"},
            "server": {"grpc": {"address": "localhost:27028"}},
            "advancedConfigs": {"replication": {"mongodb": replication}, "autoEmbedding": {"materializedView": views}},
        };
        let (config, unknown) = crate::config::parse(&config).unwrap();
        assert!(unknown.is_empty());
        [Settings::of_indexes(&config), Settings::of_views(&config)]
    }

    /// Initial syncs, change streams, synonym syncs and the connections for all but change streams.
    fn limits(settings: &Settings) -> [usize; 4] {
        [
            settings.concurrent_initial_syncs,
            settings.concurrent_change_streams,
            settings.concurrent_synonym_syncs,
            settings.sync_connections(),
        ]
    }

    #[test]
    fn the_limits_are_those_of_the_config() {
        let cpus = std::thread::available_parallelism().unwrap().get();
        let [indexes, views] = settings(doc! {}, doc! {});
        assert_eq!((limits(&indexes), limits(&views)), ([cpus.min(2), 2 * cpus, 2, 2 * cpus.min(2) + 4], [1, 2 * cpus, 0, 4]));
        let [indexes, views] = settings(
            doc! {"numConcurrentInitialSyncs": 8, "numConcurrentChangeStreams": 5, "numConcurrentSynonymSyncs": 3},
            doc! {"numConcurrentChangeStreams": 6},
        );
        assert_eq!((limits(&indexes), limits(&views)), ([8, 5, 3, 21], [4, 6, 0, 10]));
    }

    /// Indexing threads, decoding threads, fetching auto-embedding streams and the getMore batch size.
    type Work = (Option<usize>, usize, usize, Option<i32>);

    fn work(settings: &Settings) -> Work {
        (settings.indexing_threads, settings.decoding_threads, settings.embedding_get_mores, settings.get_more_batch_size)
    }

    #[rstest::rstest]
    #[case::defaults(doc! {}, doc! {}, |cpus: usize| [None, Some(cpus)].map(|indexing| (indexing, (cpus / 2).max(1), (cpus / 2).max(1), None)))]
    #[case::of_the_config(
        doc! {"numIndexingThreads": 3, "numChangeStreamDecodingThreads": 5, "numConcurrentChangeStreams": 12},
        doc! {"numIndexingThreads": 7, "numChangeStreamDecodingThreads": 2, "maxInFlightEmbeddingGetMores": 9, "embeddingGetMoreBatchSize": 50},
        |_| [(None, 5, 3, None), (Some(7), 2, 9, Some(50))],
    )]
    fn the_parallel_work_is_limited_as_the_config_says(
        #[case] replication: Document,
        #[case] views: Document,
        #[case] expected: fn(usize) -> [Work; 2],
    ) {
        let cpus = std::thread::available_parallelism().unwrap().get();
        let [indexes, views] = settings(replication, views);
        assert_eq!([work(&indexes), work(&views)], expected(cpus));
    }
}
