//! A fake Voyage AI embedding provider that mongot calls over plain HTTP.

mod vectors;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use bson::{Bson, Document};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub use axum::http::StatusCode as HttpStatus;
pub use vectors::hash_vector;

/// The host name mongot uses for the provider.
pub const EMBEDDING_HOST: &str = "embedding";
/// The path the provider serves; `<embeddingUrl>` points here.
pub const EMBEDDING_PATH: &str = "/v1/embeddings";

/// A running provider.
pub struct Provider {
    state: Arc<Mutex<ProviderState>>,
    port: u16,
    server: JoinHandle<()>,
}

/// How the provider answers in one scenario.
#[derive(Debug, Clone, Default)]
pub struct Model {
    pub dimensions: usize,
    /// Fixed vectors for some texts; other texts get the hash vector.
    pub vectors: BTreeMap<String, Vec<f64>>,
}

/// A scripted response for the next requests.
#[derive(Debug, Clone)]
pub struct Fault {
    /// How many requests it answers; `None` for every request.
    pub remaining: Option<u32>,
    pub status: Option<StatusCode>,
    pub body: Option<Document>,
    pub delay: Option<Duration>,
}

/// One request the provider received.
#[derive(Debug, Clone)]
pub struct Request {
    pub body: Bson,
    pub headers: Document,
}

#[derive(Debug, Default)]
struct ProviderState {
    model: Option<Model>,
    faults: Vec<Fault>,
    received: Vec<Request>,
}

/// The provider cannot listen.
#[derive(Debug, thiserror::Error)]
#[error("cannot listen on {address}: {source}")]
pub struct ListenError {
    address: String,
    source: std::io::Error,
}

impl Provider {
    /// Listens on `bind_ip` on a free port.
    pub async fn start(bind_ip: &str) -> Result<Self, ListenError> {
        let address = format!("{bind_ip}:0");
        let listener = TcpListener::bind(&address)
            .await
            .map_err(|source| ListenError {
                address: address.clone(),
                source,
            })?;
        let port = listener
            .local_addr()
            .map_err(|source| ListenError { address, source })?
            .port();
        let state = Arc::new(Mutex::new(ProviderState::default()));
        let app = Router::new()
            .route(EMBEDDING_PATH, post(embed))
            .with_state(Arc::clone(&state));
        let server = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                tracing::warn!(error = %e, "embedding provider stopped");
            }
        });
        Ok(Self {
            state,
            port,
            server,
        })
    }

    /// The URL mongot calls, as the `<embeddingUrl>` placeholder.
    pub fn url(&self) -> String {
        format!("http://{EMBEDDING_HOST}:{}{EMBEDDING_PATH}", self.port)
    }

    /// Clears faults and requests and sets the model of the next scenario.
    pub fn reset(&self, model: Option<Model>) {
        let mut state = lock(&self.state);
        *state = ProviderState {
            model,
            ..ProviderState::default()
        };
    }

    pub fn arm(&self, fault: Fault) {
        lock(&self.state).faults.push(fault);
    }

    pub fn received(&self) -> Vec<Request> {
        lock(&self.state).received.clone()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn embed(
    State(state): State<Arc<Mutex<ProviderState>>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let parsed: Option<serde_json::Value> = serde_json::from_str(&body).ok();
    let (fault, model) = {
        let mut state = lock(&state);
        state.received.push(Request {
            body: parsed
                .clone()
                .and_then(|v| Bson::try_from(v).ok())
                .unwrap_or(Bson::String(body.clone())),
            headers: header_document(&headers),
        });
        (take_fault(&mut state.faults), state.model.clone())
    };
    if let Some(delay) = fault.as_ref().and_then(|f| f.delay) {
        tokio::time::sleep(delay).await;
    }
    if let Some(fault) = fault.filter(|f| f.status.is_some() || f.body.is_some()) {
        let status = fault.status.unwrap_or(StatusCode::OK);
        let body = fault
            .body
            .map(|b| Bson::Document(b).into_relaxed_extjson())
            .unwrap_or_else(|| serde_json::json!({}));
        return (status, axum::Json(body)).into_response();
    }
    match (parsed, model) {
        (Some(request), Some(model)) => match vectors::respond(&request, &model) {
            Ok(response) => axum::Json(response).into_response(),
            Err(message) => (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({ "detail": message })),
            )
                .into_response(),
        },
        (None, _) => (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "detail": "body is not JSON" })),
        )
            .into_response(),
        (_, None) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({ "detail": "no embedding setup in this scenario" })),
        )
            .into_response(),
    }
}

fn take_fault(faults: &mut [Fault]) -> Option<Fault> {
    let index = faults.iter().position(|f| f.remaining != Some(0))?;
    let fault = faults.get_mut(index)?;
    if let Some(n) = &mut fault.remaining {
        *n -= 1;
    }
    Some(fault.clone())
}

fn header_document(headers: &HeaderMap) -> Document {
    headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_owned(),
                Bson::String(String::from_utf8_lossy(v.as_bytes()).into_owned()),
            )
        })
        .collect()
}

/// Locks a mutex. No code panics while holding one, so a poisoned lock still holds consistent data.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
