//! Requests to the Voyage AI embedding API (`VoyageClient`, `VoyageApiSchema`).

use std::time::Duration;

use base64::Engine;
use bson::spec::BinarySubtype;
use bson::{Binary, Bson};
use serde::{Deserialize, Serialize};

use super::Embedder;
use crate::definition::{AutoEmbed, EmbedQuantization};
use crate::engine::vector::Vector;
use crate::metrics::embedding::{Request as Meters, Workload};
use crate::models;
use crate::replication::mongod::{Cause, Failure};

const BATCH_TOO_LARGE: &str = "Please lower the number of tokens in the batch";
const FIRST_RETRY_WAIT: Duration = Duration::from_millis(200);
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
/// `DEFAULT_ERROR_HANDLING_CONFIG`: after this many retries the batch fails for the moment, and
/// replication takes it up again from its last position.
const MAX_RETRIES: u32 = 50;
/// Each wait is up to this share longer or shorter, so writers that failed together do not retry
/// together.
const JITTER: f64 = 0.1;
/// `getBatchSize` and `getBatchTokenLimit` of the Voyage models.
const BATCH_TEXTS: usize = 1000;
const BATCH_TOKENS: f64 = 120_000.0;
/// `DEFAULT_AVG_CHAR_SIZE_PER_TOKEN`, and `FALLBACK_AVG_CHAR_SIZE_PER_TOKEN` for a batch the
/// provider found too large.
const CHARACTERS_PER_TOKEN: f64 = 3.0;
const CAREFUL_CHARACTERS_PER_TOKEN: f64 = 0.33;

/// What a request is for. Queries have their own key and are never retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Query,
    Document,
}

/// Why the provider gave no embeddings. The texts are the reference's and are shown to users.
#[derive(Debug, thiserror::Error)]
pub enum EmbedError {
    #[error("Embedding provider rate limit exceeded, retry later")]
    RateLimited,
    #[error("Got invalid request, fail fast and give up retries. Response body: {0}.")]
    InvalidRequest(String),
    #[error("Got non OK status from response, status code: {0}")]
    Status(u16),
    #[error("{0}")]
    Transport(String),
}

/// The request body, in the order the reference writes it.
#[derive(Serialize)]
struct Request<'a> {
    input_type: Tier,
    model: &'a str,
    input: &'a [&'a str],
    encoding_format: &'a str,
    truncation: bool,
    output_dimension: i32,
    output_dtype: &'a str,
}

#[derive(Deserialize)]
struct Response {
    data: Vec<Embedding>,
    #[serde(default)]
    usage: Usage,
}

#[derive(Default, Deserialize)]
struct Usage {
    #[serde(default)]
    total_tokens: u64,
}

#[derive(Deserialize)]
struct Embedding {
    embedding: String,
}

impl Embedder {
    /// The embedding of a query text for `field` by `model`.
    pub async fn embed_query(&self, field: &AutoEmbed, model: &str, text: &str) -> Result<Vector, EmbedError> {
        let mut meters = Meters::new(model, Workload::Query, 1);
        let embedded = self.embed(&mut meters, Tier::Query, model, field, &[text]).await;
        meters.finish(embedded.is_ok());
        let embedded = embedded?.pop();
        let embedded = embedded.ok_or_else(|| EmbedError::Transport("Expected exactly one embedding result, got 0".to_owned()))?;
        let vector = Vector::read(&embedded).unwrap_or_else(|| Err("the embedding is not a vector".to_owned()));
        vector.map_err(EmbedError::Transport)
    }

    /// The embeddings of document texts, in their order, requested in batches by an estimate of
    /// their tokens (`EmbeddingServiceManager.embedAsync`). A failed request is repeated with
    /// growing waits, and then fails transiently. A batch the provider finds too large is split by
    /// a careful estimate; a rejected failure means that this was too large as well.
    pub async fn embed_documents(&self, field: &AutoEmbed, texts: &[&str], workload: Workload) -> Result<Vec<Bson>, Failure> {
        let mut vectors = Vec::new();
        for batch in batches(texts, CHARACTERS_PER_TOKEN) {
            match self.embed_batch(field, &batch, workload).await {
                Err(Failure::Rejected(_too_large)) => {
                    for smaller in batches(&batch, CAREFUL_CHARACTERS_PER_TOKEN) {
                        vectors.extend(self.embed_batch(field, &smaller, workload).await?);
                    }
                }
                embedded => vectors.extend(embedded?),
            }
        }
        Ok(vectors)
    }

    async fn embed_batch(&self, field: &AutoEmbed, texts: &[&str], workload: Workload) -> Result<Vec<Bson>, Failure> {
        let (mut wait, mut retry) = (FIRST_RETRY_WAIT, 0);
        let mut meters = Meters::new(&field.model, workload, texts.len());
        loop {
            retry += 1;
            self.limiter.acquire().await;
            match self.embed(&mut meters, Tier::Document, &field.model, field, texts).await {
                Ok(vectors) => {
                    meters.finish(true);
                    return Ok(vectors);
                }
                Err(EmbedError::InvalidRequest(body)) if body.contains(BATCH_TOO_LARGE) => {
                    meters.finish(false);
                    return Err(Failure::Rejected(body));
                }
                Err(e) => {
                    let problem = document_problem(e);
                    if retry > MAX_RETRIES {
                        meters.finish(false);
                        return Err(Failure::Transient(Cause::own(0, &problem)));
                    }
                    let warning = format!("Failed embedding call in retry time: {retry}, retrying");
                    crate::warn!("com.xgen.mongot.embedding.providers.EmbeddingProviderManager", &warning, "error" => problem);
                }
            }
            tokio::time::sleep(wait.mul_f64(rand::random_range(1.0 - JITTER..=1.0 + JITTER))).await;
            wait = (wait * 2).min(MAX_RETRY_WAIT);
        }
    }

    /// One attempt, recorded in `meters`.
    async fn embed(
        &self,
        meters: &mut Meters<'_>,
        tier: Tier,
        model: &str,
        field: &AutoEmbed,
        texts: &[&str],
    ) -> Result<Vec<Bson>, EmbedError> {
        let started = meters.attempt();
        let result = self.request(tier, model, field, texts).await;
        match &result {
            Ok((_, tokens)) => meters.answered(started, *tokens),
            Err(e) => meters.failed(e.status()),
        }
        result.map(|(vectors, _)| vectors)
    }

    /// One request, which gives the embeddings and the tokens they took. Every text must be
    /// non-empty: the provider rejects empty inputs.
    async fn request(&self, tier: Tier, model: &str, field: &AutoEmbed, texts: &[&str]) -> Result<(Vec<Bson>, u64), EmbedError> {
        let _turn = self.turns.take().await;
        let quantization = field.quantization.unwrap_or(EmbedQuantization::Float);
        // The provider's encoding, the BSON vector type that holds it, and what to add to a byte.
        let (output_dtype, vector_type, offset) = match quantization {
            EmbedQuantization::Float | EmbedQuantization::Binary => ("float", 0x27, 0),
            EmbedQuantization::Scalar => ("int8", 0x03, 0),
            EmbedQuantization::BinaryNoRescore => ("binary", 0x10, 128),
        };
        let request = Request {
            input_type: tier,
            model,
            input: texts,
            encoding_format: "base64",
            truncation: tier == Tier::Document,
            output_dimension: field.num_dimensions.as_ref().map_or(models::OUTPUT_DIMENSIONS, |dimensions| dimensions.0),
            output_dtype,
        };
        let (key, timeout) = match tier {
            Tier::Query => (&self.query_key, Duration::from_secs(30)),
            Tier::Document => (&self.indexing_key, Duration::from_secs(310)),
        };
        let tier_name = if tier == Tier::Query { "query" } else { "document" };
        let post = self.http.post(&self.endpoint).timeout(timeout).bearer_auth(key);
        let post = post.header("User-Agent", "mongot/UNKNOWN (UNKNOWN)").header("X-Voyage-Model", model).header("X-Voyage-Tier", tier_name);
        let transport = |e: reqwest::Error| EmbedError::Transport(e.to_string());
        let response = post.json(&request).send().await.map_err(transport)?;
        let status = response.status().as_u16();
        let body = response.text().await.map_err(transport)?;
        match status {
            400 => return Err(EmbedError::InvalidRequest(body)),
            429 => return Err(EmbedError::RateLimited),
            408 => return Err(EmbedError::Transport(format!("Timeout exception (HTTP 408). Response body: {body}"))),
            401.. => return Err(EmbedError::Status(status)),
            _ => {}
        }
        let response: Response = serde_json::from_str(&body).map_err(|e| EmbedError::Transport(e.to_string()))?;
        let vector = |(index, embedding): (usize, Embedding)| {
            let invalid = |problem: &str| EmbedError::Transport(format!("\"data[{index}].embedding\" {problem}"));
            let decoded = base64::engine::general_purpose::STANDARD.decode(embedding.embedding);
            let values = decoded.map_err(|_e| invalid("Invalid base64 for embedding"))?;
            if output_dtype == "float" && values.len() % size_of::<f32>() != 0 {
                return Err(invalid("float embedding byte length is not a multiple of 4"));
            }
            let bytes = [vector_type, 0].into_iter().chain(values.into_iter().map(|byte| byte.wrapping_add(offset))).collect();
            Ok(Bson::Binary(Binary { subtype: BinarySubtype::Vector, bytes }))
        };
        let tokens = response.usage.total_tokens;
        Ok((response.data.into_iter().enumerate().map(vector).collect::<Result<_, _>>()?, tokens))
    }
}

impl EmbedError {
    /// The HTTP status of the reply, if there was one.
    fn status(&self) -> Option<u16> {
        match self {
            Self::RateLimited => Some(429),
            Self::InvalidRequest(_) => Some(400),
            Self::Status(status) => Some(*status),
            Self::Transport(_) => None,
        }
    }
}

/// What a failed request for documents says. A rejected batch blocks the index, so its text says
/// so, with as much of the response as `StringUtils.abbreviate(body, 500)` keeps.
fn document_problem(error: EmbedError) -> String {
    let EmbedError::InvalidRequest(body) = error else { return error.to_string() };
    let body = if body.chars().count() > 500 { format!("{}...", body.chars().take(497).collect::<String>()) } else { body };
    format!(
        "Got invalid request from embedding provider (HTTP 400); index will block and retry at its checkpoint until resolved or AUTO_EMBEDDING_400_SKIP is enabled. Response body: {body}."
    )
}

/// `EmbeddingServiceManager.generateBatches`: batches of at most [`BATCH_TEXTS`] texts, and
/// under [`BATCH_TOKENS`] tokens at `characters_per_token` UTF-16 units each, unless one text is
/// more.
fn batches<'a>(texts: &[&'a str], characters_per_token: f64) -> Vec<Vec<&'a str>> {
    let mut batches: Vec<Vec<&str>> = Vec::new();
    let mut tokens = 0.0;
    for text in texts {
        let text_tokens = text.encode_utf16().count() as f64 / characters_per_token;
        match batches.last_mut().filter(|batch| batch.len() < BATCH_TEXTS && tokens + text_tokens < BATCH_TOKENS) {
            Some(batch) => batch.push(text),
            None => {
                batches.push(vec![text]);
                tokens = 0.0;
            }
        }
        tokens += text_tokens;
    }
    batches
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::embedding::stand_in::{self, Requests};

    #[rstest::rstest]
    #[case::one(1)]
    #[case::three(3)]
    #[tokio::test(flavor = "multi_thread")]
    async fn no_more_requests_run_at_once_than_there_are_embedding_threads(#[case] threads: usize) {
        let requests = Arc::new(Requests::default());
        let embedder = Arc::new(stand_in::embedder(stand_in::provider(requests.clone()).await, threads));
        let field = stand_in::field("text", 1, EmbedQuantization::Float);
        let embedded = (0..6).map(|_| {
            let (embedder, field) = (embedder.clone(), field.clone());
            tokio::spawn(async move { embedder.embed_documents(&field, &["a text"], Workload::CollectionScan).await })
        });
        for vectors in futures::future::join_all(embedded).await {
            assert_eq!(vectors.unwrap().unwrap().len(), 1);
        }
        assert_eq!(requests.most.load(Ordering::Relaxed), threads);
    }

    #[rstest::rstest]
    #[case::unavailable(503, "Got non OK status from response, status code: 503")]
    #[case::timed_out(408, "Timeout exception (HTTP 408). Response body: ")]
    #[case::invalid(
        400,
        "Got invalid request from embedding provider (HTTP 400); index will block and retry at its checkpoint until resolved or AUTO_EMBEDDING_400_SKIP is enabled. Response body: ."
    )]
    #[tokio::test(start_paused = true)]
    async fn a_batch_fails_for_the_moment_after_fifty_retries(#[case] status: u16, #[case] expected: &str) {
        let requests = Arc::new(Requests::default());
        requests.status.store(status, Ordering::Relaxed);
        let embedder = stand_in::embedder(stand_in::provider(requests.clone()).await, 1);
        let started = tokio::time::Instant::now();
        let embedded =
            embedder.embed_documents(&stand_in::field("text", 1, EmbedQuantization::Float), &["a text"], Workload::CollectionScan).await;
        let Err(Failure::Transient(cause)) = embedded else { panic!("the batch does not fail for the moment") };
        assert_eq!(cause.message, expected);
        assert_eq!(requests.answered.load(Ordering::Relaxed), 1 + MAX_RETRIES as usize);
        // 200 ms doubling up to 10 s: 12.6 s, then 44 waits of 10 s, each 10 % shorter at most.
        assert!(started.elapsed() >= Duration::from_secs_f64(452.6 * 0.9), "{:?}", started.elapsed());
    }

    #[rstest::rstest]
    #[case::at_most_a_thousand_texts(vec!["y".to_owned(); 1001], CHARACTERS_PER_TOKEN, &[1000, 1])]
    #[case::below_the_token_limit(vec!["x".repeat(179_999); 2], CHARACTERS_PER_TOKEN, &[2])]
    #[case::at_the_token_limit(vec!["x".repeat(180_000); 2], CHARACTERS_PER_TOKEN, &[1, 1])]
    #[case::in_utf16_units(vec!["\u{1F600}".repeat(90_000); 2], CHARACTERS_PER_TOKEN, &[1, 1])]
    #[case::careful(vec!["x".repeat(13_000); 4], CAREFUL_CHARACTERS_PER_TOKEN, &[3, 1])]
    fn batches_hold_at_most_a_thousand_texts_below_the_token_limit(
        #[case] texts: Vec<String>,
        #[case] characters_per_token: f64,
        #[case] sizes: &[usize],
    ) {
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let batches = batches(&texts, characters_per_token);
        assert_eq!(batches.iter().map(Vec::len).collect::<Vec<_>>(), sizes);
        assert_eq!(batches.concat(), texts);
    }
}
