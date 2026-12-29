//! The meters of one materialized view (`InitializedMaterializedViewIndex`). Its insert, update,
//! delete, byte and query counters and its Lucene gauges are registered as Java registers them,
//! which never records in them.

use std::sync::Arc;

use super::progress::{Progress, Shape};
use super::{Counter, Gauge, counter, forget, gauge, unrecorded};

pub struct ViewMeters {
    generation: String,
    pub progress: Progress,
    /// At 1 while this server writes the view.
    leader: Arc<Gauge>,
    _held: Vec<Arc<Counter>>,
    _unknown: Vec<Arc<Gauge>>,
}

impl ViewMeters {
    /// For the view `collection` of the index `index_id`, of the type `kind`, at the version
    /// `user_version` of its definition.
    pub fn new(index_id: &str, user_version: u32, collection: &str, kind: &str) -> Self {
        unrecorded::register_views();
        let generation = generation(index_id, user_version);
        let own = [("generationId_logString", &*generation), ("indexId_logString", collection)];
        let of_type = [&own[..], &[("indexType", kind)]].concat();
        let query = [&of_type[..], &[("indexFeatureVersion", "4")]].concat();
        let name = |name: &str| format!("embedding.materializedView.stats.{name}");
        let mut held: Vec<Arc<Counter>> =
            ["indexing.insert", "indexing.update", "indexing.delete"].map(|kind| counter(&name(kind), &of_type)).into();
        held.push(counter(&name("indexing.totalBytesProcessed"), &own));
        held.extend(
            ["query.failedQueries", "query.highCardinalityAggQueries", "query.totalQueries"].map(|kind| counter(&name(kind), &query)),
        );
        let unknown = [
            gauge(&name("indexing.luceneVisibleOpTime"), &of_type),
            gauge(&name("indexing.sourceCollectionDocCount"), &own),
            gauge(&name("indexing.sourceCollectionCheckIndexedDocCount"), &own),
        ];
        unknown.iter().for_each(|gauge| gauge.set(f64::NAN));
        let shape = Shape {
            stats: "embedding.materializedView.stats",
            generation: &generation,
            index_id: collection,
            kind,
            replicated_kind: kind,
            statuses_with_version: false,
        };
        let progress = Progress::new(&shape);
        Self { leader: gauge(&name("leaderStatus"), &own), progress, generation, _held: held, _unknown: unknown.into() }
    }

    /// Whether these are the meters of the view at the version `user_version` of the index
    /// `index_id`.
    pub fn is_of(&self, index_id: &str, user_version: u32) -> bool {
        self.generation == generation(index_id, user_version)
    }

    /// This server writes the view from now on, or no longer (`setLeaderMode`).
    pub fn set_leader(&self, is_leader: bool) {
        self.leader.set(f64::from(u8::from(is_leader)));
    }
}

impl Drop for ViewMeters {
    fn drop(&mut self) {
        forget("generationId_logString", &self.generation);
    }
}

/// The generation of the view of the version `user_version` of the index `index_id`
/// (`MaterializedViewGenerationId.uniqueString`).
pub fn generation(index_id: &str, user_version: u32) -> String {
    format!("matview-{index_id}-u{user_version}")
}

#[cfg(test)]
mod tests {
    use bson::{Bson, Timestamp};

    use super::*;
    use crate::model::Status;

    #[test]
    fn a_view_shows_what_java_registers_for_it_and_never_records() {
        let meters = ViewMeters::new("6b40", 2, "6b40-abc-1-0", "vector_search_auto_embedding");
        let text = crate::metrics::render();
        let own = "generationId_logString=\"matview-6b40-u2\",indexId_logString=\"6b40-abc-1-0\"";
        assert!(text.contains(&format!("mongot_embedding_materializedView_stats_indexing_sourceCollectionDocCount{{{own}}} NaN")));
        assert!(text.contains(&format!(
            "mongot_embedding_materializedView_stats_indexing_insert_total{{{own},indexType=\"vector_search_auto_embedding\"}} 0.0"
        )));
        assert!(text.contains(
            "mongot_embedding_materializedView_stats_query_numCandidatesPerQuery_bucket{quantization=\"binaryQuantized\",le=\"2000.0\"} 0"
        ));
        assert!(text.contains("mongot_embedding_materializedView_stats_query_feature_total{name=\"aggregation\"} 0.0"));
        drop(meters);
        assert!(!crate::metrics::render().contains("matview-6b40-u2"));
    }

    #[test]
    fn a_view_shows_its_replication_as_java_tags_it() {
        let meters = ViewMeters::new("6b42", 0, "6b42-abc-1-0", "vector_search_auto_embedding");
        meters.set_leader(true);
        meters.progress.set_status(Status::Steady);
        meters.progress.observe_id(Status::Steady, &Bson::Int32(1));
        meters.progress.set_reached(Timestamp { time: 7, increment: 1 });
        meters.progress.failed(Status::Steady);
        let text = crate::metrics::render();
        let own = "generationId_logString=\"matview-6b42-u0\",indexId_logString=\"6b42-abc-1-0\"";
        let of_type = format!("{own},indexType=\"vector_search_auto_embedding\"");
        let stats = "mongot_embedding_materializedView_stats";
        for line in [
            format!("{stats}_leaderStatus{{{own}}} 1.0\n"),
            format!("{stats}_indexFeatureVersion{{{own}}} 4.0\n"),
            format!("{stats}_indexStatusCode{{{of_type},status=\"STEADY\"}} 1.0\n"),
            format!("{stats}_indexStatusCode{{{of_type},status=\"INITIAL_SYNC\"}} 0.0\n"),
            format!("{stats}_indexing_replicationLagMs{{{of_type}}} 0.0\n"),
            format!("{stats}_indexing_replicationOpTime{{{own}}} 3.0064771073E10\n"),
            format!("{stats}_indexing_maxPossibleReplicationOpTime{{{own}}} 3.0064771073E10\n"),
            format!(
                "{stats}_indexing_steadyStateExceptions_total{{generationId_logString=\"matview-6b42-u0\",indexFeatureVersion=\"4\",indexId_logString=\"6b42-abc-1-0\"}} 1.0\n"
            ),
            format!("{stats}_replication_steadyState_idFieldType{{bsonType=\"INT32\",{of_type}}} 1.0\n"),
        ] {
            assert!(text.contains(&line), "{line}");
        }
        assert!(
            text.contains(&format!("{stats}_indexing_indexingBatchDurations_seconds_count{{indexType=\"vector_search_auto_embedding\""))
        );
    }
}
