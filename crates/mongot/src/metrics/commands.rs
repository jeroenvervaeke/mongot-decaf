//! The meters of the commands (`CommandRegistry`, `SearchCommand.Metrics` and
//! `VectorSearchCommand.Metrics`).

use std::sync::Arc;
use std::time::Instant;

use bson::RawDocumentBuf;
use serde::Serialize;

use super::{Counter, Gauge, Held, Quantiles, Timer, count, counter, gauge, meters, timer};
use crate::definition::Quantization;
use crate::errors::{CommandError, MAX_TIME_MS_EXPIRED};

/// How long a command takes.
pub struct Latency {
    total: Timer,
    /// Writing the reply as BSON, for the commands that have large ones.
    serialization: Option<Timer>,
}

impl Latency {
    fn new(command: &str) -> Self {
        Self { total: timer(&format!("command.{command}CommandTotalLatency"), "seconds", &[], Quantiles::Hidden), serialization: None }
    }

    fn detailed(command: &str) -> Self {
        let timer = |part, unit| timer(&format!("command.{command}Command{part}Latency"), unit, &[], Quantiles::Shown);
        Self { total: timer("Total", "seconds"), serialization: Some(timer("Serialization", "microseconds")) }
    }

    /// The reply as the document that goes on the wire.
    pub fn encode(&self, reply: &impl Serialize) -> Result<RawDocumentBuf, bson::error::Error> {
        let started = Instant::now();
        let encoded = crate::bsonx::encode(reply);
        self.serialization.iter().for_each(|timer| timer.since(started));
        encoded
    }

    pub fn since(&self, started: Instant) {
        self.total.since(started);
    }
}

/// Records a `vectorSearch` that ran since `started` by the size of its index in `bytes`, the
/// quantization of the searched field, if a vector index has it, and whether it searched nested
/// vectors (`recordVectorSearchCommandLatency`).
pub fn record_by_index_size(started: Instant, bytes: f64, quantization: Option<Quantization>, nested: bool) {
    const GIB: f64 = 1_073_741_824.0;
    let size = match bytes / GIB {
        gib if gib < 1.0 => "small",
        gib if gib < 10.0 => "medium",
        gib if gib < 100.0 => "large",
        _ => "xlarge",
    };
    let quantization = match quantization {
        None => "unknown",
        Some(Quantization::None) => "unquantized",
        Some(Quantization::Scalar) => "scalar_quantized",
        Some(Quantization::Binary) => "binary_quantized",
    };
    let tags = [("indexSizeCategory", size), ("isNested", if nested { "true" } else { "false" }), ("quantizationType", quantization)];
    timer("search.metrics.vectorSearchCommandTotalLatencyByIndexSize", "seconds", &tags, Quantiles::Shown).since(started);
}

meters! {
    /// The commands that clients send.
    COMMANDS: Commands {
        first_requests: Arc<Counter> = counter("command.totalRequests", &[("retry", "false")]);
        retried_requests: Arc<Counter> = counter("command.totalRequests", &[("retry", "true")]);
        unknown: Arc<Counter> = counter("command.unknownCommands", &[]);
        unavailable_retries: Arc<Counter> = counter("indexUnavailable.envoyRetry", &[]);
        buildinfo: Latency = Latency::new("buildinfo");
        get_more: Latency = Latency::detailed("getMore");
        hello: Latency = Latency::new("hello");
        is_master: Latency = Latency::new("isMaster");
        ismaster: Latency = Latency::new("ismaster");
        kill_cursors: Latency = Latency::new("killCursors");
        manage_search_index: Latency = Latency::new("manageSearchIndex");
        materialize_vector_search: Latency = Latency::detailed("materializeVectorSearch");
        ping: Latency = Latency::new("ping");
        plan_sharded_search: Latency = Latency::detailed("planShardedSearch");
        search_beta: Latency = Latency::new("searchBeta");
        search: Latency = Latency::detailed("search");
        vector_search: Latency = Latency::detailed("vectorSearch");
    }

    /// The queries in `search` and `vectorSearch` commands.
    QUERIES: Queries {
        searches: Arc<Counter> = query_counter("searchCommandTotalCount");
        invalid_searches: Arc<Counter> = query_counter("searchCommandInvalidQueries");
        searches_without_index: Arc<Counter> = query_counter("searchCommandNonexistentIndex");
        searches_with_deadline: Arc<Counter> = query_counter("searchQueriesWithDeadline");
        searches_timed_out: Arc<Counter> = query_counter("searchQueriesTimedOut");
        vector_searches: Arc<Counter> = query_counter("vectorSearchCommandTotalCount");
        invalid_vector_searches: Arc<Counter> = query_counter("vectorSearchCommandInvalidQueries");
        vector_searches_without_index: Arc<Counter> = query_counter("vectorSearchCommandNonexistentIndex");
        vector_searches_with_deadline: Arc<Counter> = query_counter("vectorQueriesWithDeadline");
        vector_searches_timed_out: Arc<Counter> = query_counter("vectorQueriesTimedOut");
        vector_searches_on_unavailable: Arc<Counter> = counter("search_metrics.vectorSearchCommandUnavailableIndex", &[("indexEngine", "LUCENE")]);
        other_embedding_model: Arc<Counter> = query_counter("vectorSearchCommandExpectedModelMismatches");
        on_view: Arc<Counter> = query_counter("queriesAgainstView");
        on_view_source: Arc<Counter> = query_counter("queriesAgainstViewSourceCollection");
        exact: Arc<Counter> = query_counter("exactVectorSearchQueries");
        approximate: Arc<Counter> = query_counter("approximateVectorSearchQueries");
        embedded: Arc<Counter> = query_counter("autoEmbeddingVectorSearchQueries");
        embedded_text: Arc<Counter> = query_counter("autoEmbeddingTextVectorSearchQueries");
        embedded_multi_modal: Arc<Counter> = query_counter("autoEmbeddingMultiModalVectorSearchQueries");
        running_exact: Arc<Gauge> = gauge("search_metrics.concurrentExactQueries", &[]);
        running_approximate: Arc<Gauge> = gauge("search_metrics.concurrentApproximateQueries", &[]);
        running_embedded: Arc<Gauge> = gauge("search_metrics.concurrentAutoEmbeddingQueries", &[]);
        float_vectors: Arc<Counter> = query_counter("bsonFloatVectorQueries");
        float16_vectors: Arc<Counter> = query_counter("bsonFloat16VectorQueries");
        byte_vectors: Arc<Counter> = query_counter("bsonByteVectorQueries");
        bit_vectors: Arc<Counter> = query_counter("bsonBitVectorQueries");
        stored_source: Arc<Counter> = query_counter("vectorStoredSourceQueries");
        nested: Arc<Counter> = query_counter("nestedVectorSearchQueries");
    }
}

fn query_counter(name: &str) -> Arc<Counter> {
    counter(&format!("search_metrics.{name}"), &[])
}

impl Commands {
    /// The meters of a command that this server knows.
    pub fn latency_of(&self, command: &str) -> Option<&Latency> {
        Some(match command {
            "buildinfo" => &self.buildinfo,
            "getMore" => &self.get_more,
            "hello" => &self.hello,
            "isMaster" => &self.is_master,
            "ismaster" => &self.ismaster,
            "killCursors" => &self.kill_cursors,
            "manageSearchIndex" => &self.manage_search_index,
            "materializeVectorSearch" => &self.materialize_vector_search,
            "ping" => &self.ping,
            "planShardedSearch" => &self.plan_sharded_search,
            "searchBeta" => &self.search_beta,
            "search" => &self.search,
            "vectorSearch" => &self.vector_search,
            _ => return None,
        })
    }
}

/// How a `vectorSearch` finds its results (`VectorSearchCriteria.Type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Exact,
    Approximate,
    /// The server embeds the text of the query.
    Embedded,
}

impl Queries {
    /// Counts why a query did not run.
    pub fn count_failure(&self, command: &str, error: &CommandError, invalid: &Counter, timed_out: &Counter) {
        let exception = match error {
            CommandError::Message(_) => return invalid.inc(),
            CommandError::Coded(MAX_TIME_MS_EXPIRED, _) => return timed_out.inc(),
            CommandError::Coded(..) | CommandError::Shed => return,
            CommandError::Unavailable(_) => "IndexUnavailableException",
            CommandError::Quarantined(_) => "QuarantinedIndexException",
        };
        count(
            &format!("search_metrics.{command}CommandInternalFailures"),
            &[("exceptionName", exception), ("errorType", "userFacingError")],
        );
    }

    /// Counts a query on an index that reads a view: one that names the view, or its collection.
    pub fn count_view(&self, names_view: bool) {
        let counter = if names_view { &self.on_view } else { &self.on_view_source };
        counter.inc();
    }

    /// Counts a `vectorSearch`, and shows it as running until the guard is dropped.
    pub fn start(&self, kind: Kind) -> Held {
        let (count, running) = match kind {
            Kind::Exact => (&self.exact, &self.running_exact),
            Kind::Approximate => (&self.approximate, &self.running_approximate),
            Kind::Embedded => (&self.embedded, &self.running_embedded),
        };
        count.inc();
        running.hold()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vector_search_is_timed_by_the_size_of_its_index() {
        record_by_index_size(Instant::now(), 5.0 * 1_073_741_824.0, Some(Quantization::Scalar), true);
        let tags = "indexSizeCategory=\"medium\",isNested=\"true\",quantizationType=\"scalar_quantized\",timeUnit=\"seconds\"";
        let line = format!("mongot_search_metrics_vectorSearchCommandTotalLatencyByIndexSize_seconds_count{{{tags}}} 1");
        assert!(crate::metrics::render().contains(&line));
    }
}
