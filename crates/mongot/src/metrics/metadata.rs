//! The meters of the requests to the metadata collections (`MetadataClient`).

use std::time::Instant;

use mongodb::error::{Error, ErrorKind, RETRYABLE_WRITE_ERROR, Result};

use super::{Quantiles, timer};

/// Records a request to the metadata collection `collection`. `operation` is its name in the
/// reference.
pub async fn timed<T>(collection: &str, operation: &str, request: impl IntoFuture<Output = Result<T>>) -> Result<T> {
    let started = Instant::now();
    let result = request.await;
    let outcome = match &result {
        Ok(_) => "success",
        Err(error) if is_transient(error) => "transient",
        Err(_) => "failed",
    };
    let tags = [("collection", collection), ("operation", operation), ("outcome", outcome)];
    timer("metadataService.operationLatency", "seconds", &tags, Quantiles::Hidden).since(started);
    result
}

fn is_transient(error: &Error) -> bool {
    let is_lost = matches!(*error.kind, ErrorKind::Io(_) | ErrorKind::ConnectionPoolCleared { .. } | ErrorKind::ServerSelection { .. });
    is_lost || error.contains_label(RETRYABLE_WRITE_ERROR)
}
