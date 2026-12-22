//! The HTTP probes: `/health` and `/ready` on one port, `/metrics` on another.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, RawQuery, State};
use axum::http::{Method, StatusCode};
use axum::routing::any;
use serde_json::{Value, json};

use crate::app::App;

type Reply = (StatusCode, Json<Value>);

/// Serves the health check endpoints on `listener` until the task is aborted.
pub async fn serve(app: Arc<App>, listener: tokio::net::TcpListener) -> std::io::Result<()> {
    let mut router = axum::Router::new().route("/health", any(health)).route("/ready", any(ready));
    if crate::overrides::get().is_some() {
        router = router.route("/internal/test/health", any(test_health));
    }
    axum::serve(listener, router.with_state(app)).await
}

fn bad_request() -> Reply {
    (StatusCode::BAD_REQUEST, Json(json!({"error": "BAD_REQUEST"})))
}

fn serving(serving: bool) -> Reply {
    if serving {
        (StatusCode::OK, Json(json!({"status": "SERVING"})))
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"status": "NOT_SERVING"})))
    }
}

async fn health(State(app): State<Arc<App>>, method: Method, RawQuery(query): RawQuery) -> Reply {
    if method != Method::GET || query.is_some_and(|q| !q.is_empty()) {
        return bad_request();
    }
    serving(app.health.is_healthy())
}

async fn ready(
    State(app): State<Arc<App>>,
    method: Method,
    allow: Result<Query<crate::server_state::Allow>, axum::extract::rejection::QueryRejection>,
) -> Reply {
    let (Method::GET, Ok(Query(allow))) = (method, allow) else {
        return bad_request();
    };
    match app.server_state.is_ready(&app.indexes, allow).await {
        Ok(ready) => serving(ready),
        Err(e) => {
            crate::warn!("com.xgen.mongot.server.http.ReadinessCheckRequestHandler", "Error processing readiness check http request", "stack_trace" => crate::log::chain(&e));
            // `HttpRequestHelper.RESPONSES`: this one says `status` where the bad request says `error`.
            let body = Json(json!({"status": "INTERNAL_ERROR"}));
            (StatusCode::INTERNAL_SERVER_ERROR, body)
        }
    }
}

/// The conformance suite's hook: `{"state": "healthy" | "unhealthy"}` forces the health state.
async fn test_health(State(app): State<Arc<App>>, method: Method, body: String) -> Reply {
    let state = serde_json::from_str::<Value>(&body).unwrap_or_default();
    let healthy = match (method, state["state"].as_str()) {
        (Method::POST, Some("healthy")) => true,
        (Method::POST, Some("unhealthy")) => false,
        _ => return bad_request(),
    };
    app.health_forced.store(true, std::sync::atomic::Ordering::Relaxed);
    app.health.set_healthy(healthy).await;
    serving(healthy)
}
