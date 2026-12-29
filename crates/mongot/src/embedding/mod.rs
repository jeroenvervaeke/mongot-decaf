//! Auto-embedding: mongot asks an embedding provider for the vectors of text fields, keeps them
//! in a materialized view collection on mongod and builds the vector index from that view.

pub mod budget;
mod bundle;
pub mod dependencies;
pub mod lease;
pub mod partial;
pub mod query;
mod scan_read;
#[cfg(test)]
pub mod stand_in;
pub mod view;
pub mod views;
mod voyage;
pub mod writer;

use std::time::Duration;

use bson::Document;
use tokio::sync::Mutex;
use tokio::time::Interval;

use crate::config::{Embedding, MaterializedView, Positive};
use crate::definition::{AUTO_EMBED_ROOT, AutoEmbed, set};
use crate::metrics::embedding::Workload;
use crate::mongod::read_secret;
use crate::replication::limits::Slots;
use crate::replication::mongod::Failure;

const LOGGER: &str = "com.xgen.mongot.config.provider.community.OnPremMongotBootstrapper";
const DEFAULT_ENDPOINT: &str = "https://api.voyageai.com/v1/embeddings";

/// The client of the embedding provider. It exists only when auto-embedding is on.
pub struct Embedder {
    http: reqwest::Client,
    endpoint: String,
    query_key: String,
    indexing_key: String,
    limiter: RateLimiter,
    /// One per request to the provider that may run at the same time (`numEmbeddingThreads`).
    turns: Slots,
    /// Whether this mongot writes the materialized views and their leases.
    pub is_view_writer: bool,
}

impl Embedder {
    /// `initializeEmbeddingService`: auto-embedding is on when both key files can be read. Then
    /// the models are registered.
    pub fn start(settings: &Embedding, view: &MaterializedView) -> Option<Self> {
        let (Some(query), Some(indexing)) = (&settings.query_key_file, &settings.indexing_key_file) else {
            crate::warn!(
                LOGGER,
                "Voyage API credential files not configured. Auto-embedding functionality will be disabled. To enable auto-embedding indexes, specify both queryKeyFile and indexingKeyFile in the embedding configuration."
            );
            return None;
        };
        // The provider is verified against bundled root certificates: the image has none.
        let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().filter_map(|root| reqwest::Certificate::from_der(root).ok());
        let http = reqwest::Client::builder().tls_certs_only(roots).build().map_err(|e| e.to_string());
        let secret = |file: &crate::config::FilePath| read_secret(&file.0).map_err(|e| e.to_string());
        match (secret(query), secret(indexing), http) {
            (Ok(query_key), Ok(indexing_key), Ok(http)) => {
                crate::models::register();
                let models: Vec<&str> = crate::models::registered().iter().map(|model| model.name).collect();
                crate::metrics::embedding::register(&models);
                crate::info!(LOGGER, &format!("Initialized auto-embedding with {} model(s)", crate::models::registered().len()));
                let endpoint = settings.provider_endpoint.clone().unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned());
                let is_view_writer = settings.is_auto_embedding_view_writer;
                let limiter = RateLimiter::new(&view.embedding_provider_rps_limit);
                let threads = view.num_embedding_threads.as_ref().and_then(|threads| usize::try_from(threads.0).ok());
                let turns = Slots::new("a turn to ask the embedding provider", threads.unwrap_or_else(cpus));
                Some(Self { http, endpoint, query_key, indexing_key, limiter, turns, is_view_writer })
            }
            (Err(problem), ..) | (_, Err(problem), _) | (.., Err(problem)) => {
                crate::warn!(LOGGER, "Failed to read Voyage API credential files. Auto-embedding disabled.", "stack_trace" => problem);
                None
            }
        }
    }
}

impl Embedder {
    /// Adds the embeddings of the texts of `fields` to the documents, where a materialized view
    /// would have them. The documents that have texts are embedded in [`bundle::bundles`].
    pub async fn embed_into(&self, fields: &[AutoEmbed], documents: &mut [&mut Document], workload: Workload) -> Result<(), Failure> {
        let texts: Vec<Vec<(&AutoEmbed, String)>> = documents
            .iter()
            .map(|document| fields.iter().filter_map(|field| Some((field, writer::text(document, field)?.to_owned()))).collect())
            .collect();
        for bundle in bundle::bundles(texts.iter().map(|texts| !texts.is_empty())) {
            let wanted: Vec<(&AutoEmbed, &str)> =
                bundle.iter().filter_map(|position| texts.get(*position)).flatten().map(|(field, text)| (*field, text.as_str())).collect();
            let embeddings = self.embed_bundle(wanted, workload).await?;
            for &position in &bundle {
                for (field, text) in texts.get(position).into_iter().flatten() {
                    if let (Some(document), Some(vector)) = (documents.get_mut(position), embeddings.get(field, text)) {
                        set(document, &format!("{AUTO_EMBED_ROOT}.{}", field.path), vector.clone());
                    }
                }
            }
        }
        Ok(())
    }
}

/// Spreads requests evenly over time. Without a limit nothing waits.
pub struct RateLimiter(Option<Mutex<Interval>>);

impl RateLimiter {
    pub fn new(per_second: &Option<Positive>) -> Self {
        let period = per_second.as_ref().map(|limit| Duration::from_secs(1) / limit.0.unsigned_abs());
        Self(period.map(|period| Mutex::new(tokio::time::interval(period))))
    }

    pub async fn acquire(&self) {
        if let Some(permits) = &self.0 {
            permits.lock().await.tick().await;
        }
    }
}

/// How many requests the writers of materialized views may send at the same time.
pub fn writer_connections(view: &MaterializedView) -> usize {
    const DEFAULT: usize = 4;
    view.mat_view_writer_max_connections.as_ref().and_then(|most| usize::try_from(most.0).ok()).unwrap_or(DEFAULT)
}

/// The limits that the reference checks at startup, after the config was parsed
/// (`AutoEmbeddingMaterializedViewConfig`).
pub fn check_limits(view: &MaterializedView) -> Result<(), String> {
    let limits = [
        ("matViewWriterMaxConnections", &view.mat_view_writer_max_connections, 16),
        ("embeddingProviderRpsLimit", &view.embedding_provider_rps_limit, 100),
    ];
    for (name, value, most) in limits {
        if let Some(value) = value.as_ref().filter(|value| value.0 > most) {
            return Err(format!("{name} must be at most {most}, got {}", value.0));
        }
    }
    Ok(())
}

/// The default of `numEmbeddingThreads`: one per CPU.
fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connections_of_the_view_writers_are_those_of_the_config() {
        let mut view = MaterializedView::default();
        assert_eq!(writer_connections(&view), 4);
        view.mat_view_writer_max_connections = Some(crate::config::Positive(9));
        assert_eq!(writer_connections(&view), 9);
    }
}
