//! The meters of the requests to the embedding provider (`EmbeddingProviderManager`,
//! `VoyageClient`) and of the collections that auto-embedding writes: the leases, the views and
//! their resolver.

use std::time::Instant;

use super::{Quantiles, count, counter, histogram_of_seconds, summary, timer};

const PROVIDER: (&str, &str) = ("provider", "VOYAGE");
const LATENCY_SECONDS: &[f64] = &[0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0];
/// The provider answers a query of more tokens as a document.
const QUERY_TOKEN_LIMIT: u64 = 512;
const WORKLOADS: [Workload; 3] = [Workload::Query, Workload::CollectionScan, Workload::ChangeStream];

/// What texts are embedded for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    Query,
    CollectionScan,
    ChangeStream,
}

impl Workload {
    fn tag(self) -> (&'static str, &'static str) {
        let name = match self {
            Self::Query => "QUERY",
            Self::CollectionScan => "COLLECTION_SCAN",
            Self::ChangeStream => "CHANGE_STREAM",
        };
        ("workload", name)
    }

    fn phase(self) -> (&'static str, &'static str) {
        ("phase", if self == Self::Query { "query" } else { "index" })
    }
}

/// Shows the meters of every model from the start, as the reference does.
pub fn register(models: &[&str]) {
    counter("materializedViewWriter.partialBulkWriteErrors", &[]);
    for model in models {
        for workload in WORKLOADS {
            let of = Request::tags(model, workload);
            let tags = [("canonicalModel", *model), PROVIDER, workload.tag()];
            for name in ["successfulRequests", "failedRequests", "retriedAttempts", "attemptDeadlineExceeded"] {
                counter(&format!("embeddingServiceManager.{name}"), &of);
            }
            summary("embeddingServiceManager.attemptsPerRequestDistribution", &of);
            summary("embeddingServiceManager.batchSizePerRequestDistribution", &of);
            timer("embeddingServiceManager.requestLatency", "seconds", &of, Quantiles::Shown);
            for name in ["invalidRequestCounter", "aimdSuccessfulRequests", "aimdCongestionEvents"] {
                counter(&format!("embeddingClient.{name}"), &tags);
            }
            summary("embeddingClient.inputTokenDistribution", &tags);
            let usage = [("canonicalModel", *model), PROVIDER, workload.phase()];
            counter("autoEmbedding.tokenUsage", &usage);
            counter("autoEmbedding.embeddingRequests", &[&usage[..], &[("status", "success"), ("errorCode", "none")]].concat());
        }
    }
}

/// One request for embeddings with all its attempts.
pub struct Request<'a> {
    model: &'a str,
    workload: Workload,
    started: Instant,
    attempts: u64,
}

impl<'a> Request<'a> {
    pub fn new(model: &'a str, workload: Workload, texts: usize) -> Self {
        summary("embeddingServiceManager.batchSizePerRequestDistribution", &Self::tags(model, workload))
            .record(texts.try_into().unwrap_or(u64::MAX));
        Self { model, workload, started: Instant::now(), attempts: 0 }
    }

    /// An attempt starts. It is followed by [`Self::answered`] or [`Self::failed`].
    pub fn attempt(&mut self) -> Instant {
        if self.attempts > 0 {
            count("embeddingServiceManager.retriedAttempts", &Self::tags(self.model, self.workload));
        }
        self.attempts += 1;
        Instant::now()
    }

    /// The provider gave the embeddings of `tokens` tokens to the attempt that began at `started`.
    pub fn answered(&self, started: Instant, tokens: u64) {
        let (model, workload) = (("canonicalModel", self.model), self.workload);
        let tier = if workload == Workload::Query && tokens <= QUERY_TOKEN_LIMIT { "query" } else { "document" };
        let unknown = [("inferenceCloud", "UNKNOWN"), ("inferenceGeography", "UNKNOWN")];
        let tags = [&[model, PROVIDER, workload.tag(), ("tier", tier)], &unknown[..]].concat();
        histogram_of_seconds("embeddingClient.embeddingRequestLatencySeconds", &tags, LATENCY_SECONDS).record(nanos(started));
        summary("embeddingClient.inputTokenDistribution", &[model, PROVIDER, workload.tag()]).record(tokens);
        let usage = [model, PROVIDER, workload.phase()];
        counter("autoEmbedding.tokenUsage", &usage).add(tokens);
        count("autoEmbedding.embeddingRequests", &[&usage[..], &[("status", "success"), ("errorCode", "none")]].concat());
    }

    /// The attempt failed, with the HTTP status of the reply if there was one.
    pub fn failed(&self, status: Option<u16>) {
        let (model, workload) = (("canonicalModel", self.model), self.workload);
        if status == Some(400) {
            count("embeddingClient.invalidRequestCounter", &[model, PROVIDER, workload.tag()]);
        }
        let code = status.map_or_else(|| "none".to_owned(), |status| status.to_string());
        count("autoEmbedding.embeddingRequests", &[model, PROVIDER, workload.phase(), ("status", "failed"), ("errorCode", &code)]);
    }

    /// The request ends, after its last attempt.
    pub fn finish(self, is_success: bool) {
        let tags = Self::tags(self.model, self.workload);
        timer("embeddingServiceManager.requestLatency", "seconds", &tags, Quantiles::Shown).since(self.started);
        count(&format!("embeddingServiceManager.{}", if is_success { "successfulRequests" } else { "failedRequests" }), &tags);
        // Queries are never repeated, and the reference counts attempts only where it repeats.
        if self.workload != Workload::Query {
            summary("embeddingServiceManager.attemptsPerRequestDistribution", &tags).record(self.attempts);
        }
    }

    fn tags(model: &str, workload: Workload) -> [(&str, &str); 3] {
        [PROVIDER, ("canonicalModel", model), workload.tag()]
    }
}

/// Records a request to a collection: `prefix` names the collection's meters and `operation` the
/// request. Every request is one attempt.
pub async fn stored<T, E>(prefix: &str, operation: &str, request: impl Future<Output = Result<T, E>>) -> Result<T, E> {
    let started = Instant::now();
    let result = request.await;
    let tags = [("operation", operation)];
    for name in ["requestLatency", "perAttemptLatency"] {
        timer(&format!("{prefix}.{name}"), "seconds", &tags, Quantiles::Shown).since(started);
    }
    // Both outcomes show from the first request on, as in the reference.
    let [succeeded, failed] = ["successfulRequests", "failedRequests"].map(|name| counter(&format!("{prefix}.{name}"), &tags));
    if result.is_ok() { succeeded } else { failed }.inc();
    result
}

fn nanos(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}
