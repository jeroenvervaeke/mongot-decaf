use std::time::Duration;

use bson::{Bson, Document, doc};

use super::{Run, StepFailure};
use crate::scenario::{HttpPort, HttpStep};

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

impl Run<'_, '_> {
    /// A request to mongot's health or metrics port. The result has `status`, `text` (the body),
    /// `json` (the body, when it parses as JSON) and `headers`; or `connectionRefused: true` when
    /// nothing answers.
    pub(super) async fn http(&mut self, step: &HttpStep) -> Result<Document, StepFailure> {
        let (method, path) = match (&step.get, &step.post, &step.method, &step.path) {
            (Some(path), None, None, None) => (reqwest::Method::GET, path.as_str()),
            (None, Some(path), None, None) => (reqwest::Method::POST, path.as_str()),
            (None, None, Some(method), Some(path)) => (
                reqwest::Method::from_bytes(method.as_bytes())
                    .map_err(|e| StepFailure::scenario(format!("http method {method}: {e}")))?,
                path.as_str(),
            ),
            _ => {
                return Err(StepFailure::scenario(
                    "http needs get, post, or method and path",
                ));
            }
        };
        let running = match &self.mongot {
            Some(mongot) => mongot
                .is_running()
                .await
                .map_err(|e| StepFailure::infrastructure(e.to_string()))?,
            None => false,
        };
        let Some(ports) = self
            .mongot
            .as_ref()
            .and_then(|m| m.ports())
            .filter(|_| running)
        else {
            return Ok(doc! { "connectionRefused": true });
        };
        let port = match step.port {
            HttpPort::HealthCheck => ports.health,
            HttpPort::Metrics => ports.metrics,
        };
        if let Some(tls) = &step.tls {
            return self.https(port, method, path, tls).await;
        }
        let client = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|e| StepFailure::infrastructure(e.to_string()))?;
        let response = match client
            .request(method, format!("http://127.0.0.1:{port}{path}"))
            .send()
            .await
        {
            Ok(r) => r,
            // A published port with nothing listening behind it accepts and then resets.
            Err(e) if e.is_connect() || e.is_request() => {
                return Ok(doc! { "connectionRefused": true });
            }
            Err(e) => return Err(StepFailure::infrastructure(e.to_string())),
        };
        let status = i64::from(response.status().as_u16());
        let headers: Document = response
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    Bson::String(String::from_utf8_lossy(v.as_bytes()).into_owned()),
                )
            })
            .collect();
        let text = response
            .text()
            .await
            .map_err(|e| StepFailure::infrastructure(e.to_string()))?;
        Ok(response_document(status, headers, text))
    }
}

/// `status`, `headers`, `text` and, when the body parses as JSON, `json`.
pub(super) fn response_document(status: i64, headers: Document, text: String) -> Document {
    let mut result = doc! { "status": status, "headers": headers };
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        && let Ok(json) = Bson::try_from(json)
    {
        result.insert("json", json);
    }
    result.insert("text", text);
    result
}
