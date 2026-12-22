//! The `advancedConfigs` section: tuning, most of which only the reference uses.

use super::*;

section!(
    /// The tuning sections that have no effect on this server are kept as they are written.
    #[serde(default)]
    #[derive(Default)]
    Advanced {
    pub indexing: Indexing,
    pub querying: Option<Querying>,
    pub replication: Replication,
    pub auto_embedding: AutoEmbedding,
    pub cursor: Cursor,
    pub search_query_admission_control: AdmissionControl,
    pub disk_monitor: DiskMonitor,
    pub ftdc: Ftdc,
});

section!(#[serde(default)] #[derive(Default)] Indexing { pub lucene: IndexingLucene, pub(super) definition: IndexDefinition });
section!(#[serde(default)] #[derive(Default)] IndexingLucene {
    refresh: Option<Bson>,
    merge_policy: Option<Bson>,
    merge_scheduler: Option<Bson>,
    pub field_limit: Option<FieldLimit>,
});
section!(#[serde(default)] #[derive(Default)] IndexDefinition { pub(super) max_embedded_documents_nesting_level: Option<u32> });
section!(#[serde(default)] #[derive(Default)] Replication { pub mongodb: MongoDb, pub initial_sync: InitialSync });
section!(#[serde(default)] #[derive(Default)] MongoDb {
    pub num_concurrent_initial_syncs: Option<Positive>,
    pub num_concurrent_change_streams: Option<Positive>,
    pub num_indexing_threads: Option<Positive>,
    pub num_concurrent_synonym_syncs: Option<Positive>,
    pub change_stream_max_time_ms: Option<Positive>,
    pub change_stream_cursor_max_time_sec: Option<Positive>,
    pub num_change_stream_decoding_threads: Option<Positive>,
    pub pause_all_initial_syncs: bool,
    pub pause_initial_sync_on_index_ids: Vec<Id>,
    #[serde(rename = "excludedChangestreamFields")]
    pub excluded_change_stream_fields: Vec<String>,
});
section!(#[serde(default)] #[derive(Default)] InitialSync { pub bufferless: Bufferless });
section!(#[serde(default)] Bufferless { pub enable_natural_order_scan: bool });

impl Default for Bufferless {
    fn default() -> Self {
        Self { enable_natural_order_scan: true }
    }
}

section!(#[serde(default)] #[derive(Default)] AutoEmbedding { pub materialized_view: MaterializedView });
section!(#[serde(default)] #[derive(Default)] MaterializedView {
    pub num_concurrent_change_streams: Option<Positive>,
    pub num_indexing_threads: Option<Positive>,
    pub num_embedding_threads: Option<Positive>,
    pub num_concurrent_initial_syncs: Option<Positive>,
    pub mat_view_writer_max_connections: Option<Positive>,
    pub max_in_flight_embedding_get_mores: Option<Positive>,
    pub embedding_get_more_batch_size: Option<Positive>,
    pub change_stream_max_time_ms: Option<Positive>,
    pub change_stream_cursor_max_time_sec: Option<Positive>,
    pub num_change_stream_decoding_threads: Option<Positive>,
    pub request_rate_limit_backoff_ms: Option<Positive>,
    pub mv_write_rate_limit_rps: Option<Positive>,
    pub embedding_provider_rps_limit: Option<Positive>,
    pub global_memory_budget_heap_percent: Option<HeapPercent>,
    pub per_batch_memory_budget_heap_percent: Option<HeapPercent>,
});
section!(Querying { pub lucene: Option<QueryingLucene> });
section!(QueryingLucene {
    pub max_clause_limit: Option<Positive>,
    #[serde(rename = "vectorFloorSegmentMB")]
    vector_floor_segment_mb: Option<PositiveReal>,
});

section!(#[serde(default)] #[derive(Default)] Cursor {
    pub(super) idle_cursor_handling_rate_ms: Option<Positive>,
    pub(super) cursor_idle_time_ms: Option<Positive>,
});

section!(#[serde(default)] AdmissionControl {
    pub thread_pool_size_multiplier: Multiplier,
    pub queue_capacity_multiplier: Multiplier,
    pub virtual_queue_capacity: bool,
    pub(super) should_retry_via_load_balancer: bool,
});

impl Default for AdmissionControl {
    fn default() -> Self {
        Self {
            thread_pool_size_multiplier: Multiplier(3.0),
            queue_capacity_multiplier: Multiplier(30.0),
            virtual_queue_capacity: false,
            should_retry_via_load_balancer: true,
        }
    }
}

section!(
    /// Fractions of the data volume in use at which replication and initial syncs pause and
    /// resume, and at which the process crashes.
    #[serde(default)]
    DiskMonitor {
        pub pause_replication_threshold: Fraction,
        pub resume_replication_threshold: Fraction,
        pub crash_threshold: Fraction,
        pub pause_initial_sync_threshold: Fraction,
        pub resume_initial_sync_threshold: Fraction,
    } |d| {
        d.pause_replication_threshold.0 < d.resume_replication_threshold.0 => "pauseReplicationThreshold must be greater than or equal to resumeReplicationThreshold";
        d.pause_initial_sync_threshold.0 < d.resume_initial_sync_threshold.0 => "pauseInitialSyncThreshold must be greater than or equal to resumeInitialSyncThreshold";
        d.resume_initial_sync_threshold.0 >= d.resume_replication_threshold.0 => "resumeInitialSyncThreshold must be less than resumeReplicationThreshold";
    }
);

impl Default for DiskMonitor {
    fn default() -> Self {
        Self {
            pause_replication_threshold: Fraction(0.90),
            resume_replication_threshold: Fraction(0.85),
            crash_threshold: Fraction(0.95),
            pause_initial_sync_threshold: Fraction(0.85),
            resume_initial_sync_threshold: Fraction(0.80),
        }
    }
}

section!(#[serde(default)] Ftdc {
    pub enabled: bool,
    pub directory_size_mb: i32,
    pub file_size_mb: i32,
    pub collection_period_millis: i32,
} |f| {
    f.directory_size_mb < 10 => "directorySizeMb must be greater than or equal to 10mb";
    f.file_size_mb < 1 => "fileSizeMb must be greater than or equal to 1mb";
    f.file_size_mb >= f.directory_size_mb => "directorSizeMb must be greater than fileSizeMb";
    f.collection_period_millis < 100 => "collectionPeriodMillis must be greater than or equal to 100ms";
});

impl Default for Ftdc {
    fn default() -> Self {
        Self { enabled: true, directory_size_mb: 100, file_size_mb: 10, collection_period_millis: 1000 }
    }
}
