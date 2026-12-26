//! The meters of one index generation, and those that all indexes share
//! (`IndexMetricsUpdater`, `IndexMetricValuesSupplier`).

use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use bson::Timestamp;

use super::progress::{FEATURE_VERSION, Progress, Shape, number};
use super::{Counter, Distribution, Gauge, Quantiles, Timer, counter, float, forget, forget_all, gauge, histogram, meters, summary, timer};
use crate::definition::Quantization;
use crate::model::{Generation, Status};

meters! {
    /// What all indexes record together.
    INDEXES: Indexes {
        commits: Timer = timer("index.stats.indexing.commitDurations", "milliseconds", &[], Quantiles::Shown);
        vector_fields_indexed: Arc<Counter> = counter("index.stats.indexing.vectorFieldsIndexed", &[]);
        batch_bytes: Arc<Distribution> = summary("index.stats.query.batchDataSize", &[]);
        batch_documents: Arc<Distribution> = summary("index.stats.query.batchDocumentCount", &[]);
        // First batches of `$search` queries that asked for a number of documents.
        extractable_limit_queries: Arc<Counter> = counter("index.stats.query.extractableLimitQueries", &[]);
        batches_per_query: Arc<Distribution> = summary("index.stats.query.getMoreCommandCallsPerQuery", &[]);
        // Finding the best hits of a `$search`, Lucene's search for top documents.
        top_docs: Timer = timer("index.stats.query.luceneTopDocsSearchLatencies", "milliseconds", &[], Quantiles::Shown);
        invalid_queries: Arc<Counter> = counter("index.stats.query.invalidQueries", &[]);
        vector_searches_over_search_indexes: Arc<Counter> = counter("index.stats.query.vectorSearchQueriesOverSearchIndexes", &[]);

        limits: Arc<Distribution> = histogram("index.stats.query.limitPerQuery", &[], &[10.0, 50.0, 100.0, 200.0, 500.0, 1000.0]);
        candidates: Arc<Distribution> = candidates("unquantized");
        scalar_candidates: Arc<Distribution> = candidates("scalarQuantized");
        binary_candidates: Arc<Distribution> = candidates("binaryQuantized");
        auto_candidates: Arc<Counter> = counter("index.stats.query.autoNumCandidatesQueries", &[]);
        auto_candidate_values: Arc<Distribution> = histogram("index.stats.query.autoNumCandidatesValues", &[], CANDIDATES);
        // Finding the nearest vectors of a `vectorSearch`.
        nearest: Timer = timer("index.stats.query.vectorSearchInitialTopDocsLatencyTimer", "milliseconds", &[], Quantiles::Shown);
    }
}

/// The buckets of the number of candidates of an approximate vector search.
const CANDIDATES: &[f64] = &[100.0, 500.0, 1000.0, 2000.0, 5000.0, 10_000.0];

/// The candidates of approximate vector searches on fields with the quantization `quantization`.
fn candidates(quantization: &str) -> Arc<Distribution> {
    histogram("index.stats.query.numCandidatesPerQuery", &[("quantization", quantization)], CANDIDATES)
}

/// The meters of one index generation. They disappear with it.
pub struct IndexMeters {
    generation: String,
    index_id: String,
    pub progress: Progress,
    /// Only for a search index with embedded documents.
    /// With the time of its value, which is kept for [`ROOTS_CACHED`].
    embedded_roots: OnceLock<(Arc<Gauge>, Mutex<Option<Instant>>)>,
    bytes_on_disk: Arc<Gauge>,
    files: Arc<Gauge>,
    largest_file: Arc<Gauge>,
    pub documents: Arc<Gauge>,
    /// Also counts documents that are deleted but still in a segment.
    pub all_documents: Arc<Gauge>,
    pub fields: Arc<Gauge>,
    /// The documents of the source collection, and of the index read right after.
    source_counts: (Arc<Gauge>, Arc<Gauge>),
    pub segments: Arc<Gauge>,
    pub vectors: Option<Arc<Gauge>>,
    pub inserts: Arc<Counter>,
    pub updates: Arc<Counter>,
    pub deletes: Arc<Counter>,
    pub bytes: Arc<Counter>,
    /// The position of the last batch that changed documents, which searches see from then on.
    visible: Arc<Gauge>,
    pub queries: Arc<Counter>,
    failed_queries: Arc<Counter>,
    /// Every batch of results, and finding and reading it. Only for `search`.
    pub batches_read: Option<(Arc<Counter>, Timer)>,
    pub vector_queries: Arc<Counter>,
    /// `$search` queries with `vectorSearch` as their operator, and those that failed. Only for
    /// search indexes.
    pub search_vector_searches: Option<(Arc<Counter>, Arc<Counter>)>,
    pub vector_query_time: Timer,
}

impl IndexMeters {
    /// `kind` is the type of the index in the tag `indexType`, such as `vector_search`.
    pub fn new(index_id: &str, generation: Generation, kind: &str) -> Self {
        let Generation { user_version, attempt } = generation;
        let generation = format!("{index_id}-f6-u{user_version}-a{attempt}");
        let own = [("generationId_logString", &*generation), ("indexId_logString", index_id)];
        let with = |more: &[(&'static str, &'static str)]| [&own[..], more].concat();
        let size = with(&[FEATURE_VERSION, ("numPartitions", "1")]);
        let of_type = [&own[..], &[("indexType", kind)]].concat();
        let query = [&of_type[..], &[FEATURE_VERSION]].concat();
        let name = |name: &str| format!("index.stats.{name}");
        let is_vector = kind.starts_with("vector_search");
        let replicated_kind = super::replication::replicated_type(kind);
        let shape = Shape { stats: "index.stats", generation: &generation, index_id, kind, replicated_kind, statuses_with_version: true };
        Self {
            progress: Progress::new(&shape),
            bytes_on_disk: gauge(&name("indexSizeBytes"), &size),
            files: gauge(&name("numFilesInIndex"), &size),
            largest_file: gauge(&name("largestIndexFileSizeBytes"), &size),
            documents: gauge(&name("numLuceneDocs"), &size),
            all_documents: gauge(&name("numLuceneMaxDocs"), &size),
            fields: gauge(&name("numLuceneFields"), &size),
            source_counts: (
                unknown(&name("indexing.sourceCollectionDocCount"), &own),
                unknown(&name("indexing.sourceCollectionCheckIndexedDocCount"), &own),
            ),
            segments: gauge(&name("segment.count"), &own),
            vectors: is_vector.then(|| gauge(&name("numVectors"), &own)),
            inserts: counter(&name("indexing.insert"), &of_type),
            updates: counter(&name("indexing.update"), &of_type),
            deletes: counter(&name("indexing.delete"), &of_type),
            bytes: counter(&name("indexing.totalBytesProcessed"), &own),
            visible: unknown(&name("indexing.luceneVisibleOpTime"), &of_type),
            queries: counter(&name("query.totalQueries"), &query),
            failed_queries: counter(&name("query.failedQueries"), &query),
            batches_read: (!is_vector).then(|| {
                let time = timer(&name("query.searchResultBatchLatencies"), "milliseconds", &with(&[FEATURE_VERSION]), Quantiles::Shown);
                (counter(&name("query.getMoreCommandCalls"), &of_type), time)
            }),
            vector_queries: counter(&name("query.vectorCommandCalls"), &[("indexType", kind)]),
            search_vector_searches: (!is_vector).then(|| {
                let tags = [("indexType", kind)];
                (counter(&name("query.searchVectorSearchQueries"), &tags), counter(&name("query.searchVectorSearchFailedQueries"), &tags))
            }),
            vector_query_time: timer(&name("query.vectorResultLatencies"), "milliseconds", &[("indexType", kind)], Quantiles::Shown),
            generation,
            index_id: index_id.to_owned(),
            embedded_roots: OnceLock::new(),
        }
    }

    /// Counts a query that the index could not answer.
    pub fn count_failed_query(&self) {
        self.failed_queries.inc();
        INDEXES.invalid_queries.inc();
    }

    pub fn set_status(&self, status: Status) {
        self.progress.set_status(status);
    }

    /// The size of the index on disk, as last measured.
    pub fn stored_bytes(&self) -> f64 {
        self.bytes_on_disk.get()
    }

    /// The source collection has `collection` documents, and the index `indexed`; `None` when the
    /// two cannot be compared or were not read.
    pub fn set_source_counts(&self, counts: Option<(u64, u64)>) {
        let (collection, indexed) = counts.map_or((f64::NAN, f64::NAN), |(collection, indexed)| (size(collection), size(indexed)));
        self.source_counts.0.set(collection);
        self.source_counts.1.set(indexed);
    }

    /// Searches see the changes up to `optime` (`ReplicationOpTimeInfo.updateVisible`).
    pub fn set_visible(&self, optime: Timestamp) {
        self.visible.set(number(optime));
    }

    /// The sync source has writes up to `optime`.
    pub fn set_possible(&self, optime: Timestamp) {
        self.progress.set_possible(optime);
    }

    /// The materialized view of the generation `view` and the lease `lease` is found, or else
    /// why not (`AutoEmbeddingGenerationMetrics`). Only the last outcome shows, as Java shows
    /// only that of the last attempt.
    pub fn set_resolution(&self, view: &str, lease: &str, resolution: Result<(), &str>) {
        let generation = ("generationId_logString", &*self.generation);
        let own = [generation, ("indexId_logString", &*self.index_id)];
        let mapping = [("materializedViewGenerationId", view), ("leaseId", lease)];
        forget_all(&[generation, ("state", "UNRESOLVED")]);
        let state = match resolution {
            Ok(()) => {
                gauge("autoEmbedding.stats.generationMapping", &[&own[..], &mapping].concat()).set(1.0);
                [("state", "RESOLVED"), ("reason", "NONE")]
            }
            Err(reason) => {
                forget_all(&[generation, ("state", "RESOLVED")]);
                forget_all(&[generation, mapping[0]]);
                [("state", "UNRESOLVED"), ("reason", reason)]
            }
        };
        gauge("autoEmbedding.stats.resolutionState", &[&own[..], &state].concat()).set(1.0);
    }

    /// Shows `count` as the root documents with embedded documents (`numEmbeddedRootDocs`) at
    /// `now`, unless the value shown is younger than a minute: Java caches it that long.
    pub fn set_embedded_roots(&self, now: Instant, count: impl FnOnce() -> usize) {
        let own = [("generationId_logString", &*self.generation), ("indexId_logString", &*self.index_id)];
        let (gauge, measured) = self.embedded_roots.get_or_init(|| (gauge("index.stats.numEmbeddedRootDocs", &own), Mutex::new(None)));
        let mut measured = measured.lock().unwrap_or_else(PoisonError::into_inner);
        if measured.is_none_or(|at| now.saturating_duration_since(at) >= ROOTS_CACHED) {
            gauge.set_count(count());
            *measured = Some(now);
        }
    }

    /// The index is stored in one file of `bytes` bytes, or in none yet.
    pub fn set_stored(&self, bytes: u64) {
        let bytes = super::float(usize::try_from(bytes).unwrap_or(usize::MAX));
        self.bytes_on_disk.set(bytes);
        self.files.set(if bytes > 0.0 { 1.0 } else { 0.0 });
        self.largest_file.set(bytes);
    }
}

impl Indexes {
    /// Records the candidates of an approximate vector search on a field with `quantization`;
    /// `chosen` when the index chose their number.
    pub fn record_candidates(&self, quantization: Quantization, candidates: usize, chosen: bool) {
        let of_quantization = match quantization {
            Quantization::None => &self.candidates,
            Quantization::Scalar => &self.scalar_candidates,
            Quantization::Binary => &self.binary_candidates,
        };
        let candidates = candidates.try_into().unwrap_or(u64::MAX);
        of_quantization.record(candidates);
        if chosen {
            self.auto_candidates.inc();
            self.auto_candidate_values.record(candidates);
        }
    }

    /// Records the size of one batch of results.
    pub fn record_batch(&self, documents: usize, bytes: usize) {
        self.batch_documents.record(documents.try_into().unwrap_or(u64::MAX));
        self.batch_bytes.record(bytes.try_into().unwrap_or(u64::MAX));
    }
}

impl Drop for IndexMeters {
    fn drop(&mut self) {
        forget("generationId_logString", &self.generation);
    }
}

/// A gauge that shows `NaN` until it is set.
fn unknown(name: &str, tags: &[(&str, &str)]) -> Arc<Gauge> {
    let gauge = gauge(name, tags);
    gauge.set(f64::NAN);
    gauge
}

/// A length in bytes, or a number of documents.
/// `CachedGauge.of(getNumEmbeddedRootDocs, Duration.ofMinutes(1))`.
const ROOTS_CACHED: Duration = Duration::from_secs(60);

pub fn size(size: u64) -> f64 {
    float(usize::try_from(size).unwrap_or(usize::MAX))
}

#[cfg(test)]
mod tests {
    use bson::Bson;

    use super::*;

    #[test]
    fn the_meters_of_an_index_show_its_status_and_lag_until_it_is_gone() {
        let index = IndexMeters::new("gone-index", Generation { user_version: 1, attempt: 0 }, "search");
        index.set_status(Status::Steady);
        index.set_possible(Timestamp { time: 5, increment: 1 });
        index.progress.set_reached(Timestamp { time: 10, increment: 1 });
        index.set_possible(Timestamp { time: 13, increment: 9 });
        let text = crate::metrics::render();
        let own = "generationId_logString=\"gone-index-f6-u1-a0\",indexFeatureVersion=\"4\",indexId_logString=\"gone-index\",indexType=\"search\"";
        assert!(text.contains(&format!("mongot_index_stats_indexStatusCode{{{own},status=\"STEADY\"}} 1.0\n")));
        assert!(text.contains(&format!("mongot_index_stats_indexStatusCode{{{own},status=\"INITIAL_SYNC\"}} 0.0\n")));
        assert_eq!(index.progress.lag(), 3000.0);
        assert!(index.visible.get().is_nan());
        let now = Instant::now();
        index.set_embedded_roots(now, || 253);
        index.set_embedded_roots(now + Duration::from_secs(59), || 254);
        assert!(crate::metrics::render().contains(
            "mongot_index_stats_numEmbeddedRootDocs{generationId_logString=\"gone-index-f6-u1-a0\",indexId_logString=\"gone-index\"} 253.0"
        ));
        index.set_embedded_roots(now + ROOTS_CACHED, || 254);
        assert_eq!(index.embedded_roots.get().map(|(gauge, _)| gauge.get()), Some(254.0));
        index.set_visible(Timestamp { time: 10, increment: 1 });
        assert_eq!(index.visible.get(), index.progress.reached());
        drop(index);
        assert!(!crate::metrics::render().contains("gone-index"));
    }

    #[test]
    fn only_a_search_index_counts_search_queries_with_the_vector_search_operator() {
        let search = IndexMeters::new("6b31", Generation::default(), "search_auto_embedding");
        let (queries, failed) = search.search_vector_searches.as_ref().expect("a search index has them");
        queries.add(2);
        failed.inc();
        let text = crate::metrics::render();
        assert!(text.contains("mongot_index_stats_query_searchVectorSearchQueries_total{indexType=\"search_auto_embedding\"} "));
        assert!(text.contains("mongot_index_stats_query_searchVectorSearchFailedQueries_total{indexType=\"search_auto_embedding\"} "));
        assert!(IndexMeters::new("6b32", Generation::default(), "vector_search").search_vector_searches.is_none());
    }

    #[test]
    fn the_candidates_of_a_vector_search_are_recorded_by_quantization() {
        let (before, chosen_before) = (INDEXES.binary_candidates.count(), INDEXES.auto_candidates.get());
        INDEXES.record_candidates(Quantization::Binary, 1500, true);
        assert!(INDEXES.binary_candidates.count() > before);
        assert!(INDEXES.auto_candidates.get() > chosen_before && INDEXES.auto_candidate_values.count() > 0);
        let text = crate::metrics::render();
        assert!(text.contains("mongot_index_stats_query_numCandidatesPerQuery_bucket{quantization=\"binaryQuantized\",le=\"2000.0\"} "));
    }

    #[test]
    fn the_type_of_the_first_id_of_a_phase_shows_while_the_index_is_in_it() {
        let meters = IndexMeters::new("6b33", Generation::default(), "search");
        meters.progress.observe_id(Status::InitialSync, &Bson::String("a".to_owned()));
        meters.progress.observe_id(Status::InitialSync, &Bson::Int32(1));
        let line = "mongot_index_stats_replication_initialSync_idFieldType{bsonType=\"STRING\",generationId_logString=\"6b33-f6-u0-a0\",indexId_logString=\"6b33\",indexType=\"search\"}";
        assert!(crate::metrics::render().contains(&format!("{line} 1.0")));
        meters.set_status(Status::Steady);
        assert!(crate::metrics::render().contains(&format!("{line} 0.0")));
    }

    #[test]
    fn only_the_last_resolution_of_the_view_of_an_index_shows() {
        let index = IndexMeters::new("6b51", Generation::default(), "vector_search_auto_embedding");
        let own = "generationId_logString=\"6b51-f6-u0-a0\",indexId_logString=\"6b51\"";
        let state = |state: &str, reason: &str| {
            format!("mongot_autoEmbedding_stats_resolutionState{{{own},reason=\"{reason}\",state=\"{state}\"}} 1.0\n")
        };
        let mapping = format!(
            "mongot_autoEmbedding_stats_generationMapping{{{own},leaseId=\"6b51-abc-1-0\",materializedViewGenerationId=\"matview-6b51-u0\"}} 1.0\n"
        );
        index.set_resolution("matview-6b51-u0", "6b51-abc-1-0", Err("COLLECTION_RESOLUTION_FAILED"));
        index.set_resolution("matview-6b51-u0", "6b51-abc-1-0", Err("EXCEEDED_DISK_LIMIT"));
        let text = crate::metrics::render();
        assert!(text.contains(&state("UNRESOLVED", "EXCEEDED_DISK_LIMIT")));
        assert!(!text.contains("COLLECTION_RESOLUTION_FAILED") && !text.contains(&mapping));
        index.set_resolution("matview-6b51-u0", "6b51-abc-1-0", Ok(()));
        let text = crate::metrics::render();
        assert!(text.contains(&state("RESOLVED", "NONE")) && text.contains(&mapping));
        assert!(!text.contains("UNRESOLVED\",") && !text.contains("EXCEEDED_DISK_LIMIT"));
    }

    #[test]
    fn the_one_file_of_an_index_is_its_largest() {
        let index = IndexMeters::new("6b30", Generation::default(), "search");
        index.set_stored(86_261);
        let size = "generationId_logString=\"6b30-f6-u0-a0\",indexFeatureVersion=\"4\",indexId_logString=\"6b30\",numPartitions=\"1\"";
        let text = crate::metrics::render();
        assert!(text.contains(&format!("mongot_index_stats_numFilesInIndex{{{size}}} 1.0\n")));
        assert!(text.contains(&format!("mongot_index_stats_largestIndexFileSizeBytes{{{size}}} 86261.0\n")));
        assert!(text.contains(&format!("mongot_index_stats_indexSizeBytes{{{size}}} 86261.0\n")));
    }
}
