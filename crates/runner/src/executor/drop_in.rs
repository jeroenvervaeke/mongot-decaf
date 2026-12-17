//! The start half of the drop-in contract: the image starts the way a user starts it.

use std::time::Duration;

use tokio::time::Instant;

use super::Environment;
use crate::config;
use crate::docker::DockerError;
use crate::mongot::{Cleanup, Mongot};

/// How long the image may take until `/health` answers 200 (chapter 17).
const HEALTHY_WITHIN: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// The image did not start the way the drop-in contract requires.
#[derive(Debug, thiserror::Error)]
pub enum DropInError {
    #[error("cannot render base-config.yaml: {0}")]
    Config(String),
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("cannot build the HTTP client: {0}")]
    Client(reqwest::Error),
    #[error("mongot exited before /health answered 200; its log ends with:\n{logs}")]
    Exited { logs: String },
    #[error("/health did not answer 200 within {HEALTHY_WITHIN:?}; its log ends with:\n{logs}")]
    Unhealthy { logs: String },
}

impl Environment {
    /// Starts the mongot image with its own entrypoint and the rendered `base-config.yaml` at the
    /// default config path, then waits until `/health` answers 200. Returns how long that took.
    pub async fn drop_in_start(&mut self) -> Result<Duration, DropInError> {
        let rendered = self.placeholders().fill_value(self.base_config.clone());
        let yaml = config::to_yaml(&rendered).map_err(|e| DropInError::Config(e.to_string()))?;
        let mut mongot =
            Mongot::create(self.mongot_spec(format!("{}-dropin", self.prefix), &self.mongot_image))
                .await?;
        let result = start_and_wait(&mut mongot, yaml.as_bytes()).await;
        let cleanup = if result.is_ok() {
            Cleanup::RemoveAll
        } else {
            self.on_failure
        };
        mongot.remove(cleanup).await?;
        result
    }
}

async fn start_and_wait(mongot: &mut Mongot, config: &[u8]) -> Result<Duration, DropInError> {
    mongot
        .write_conformance_files(&[Environment::password_file()])
        .await?;
    let started = Instant::now();
    let ports = mongot.start_as_user(config).await?;
    let url = format!("http://127.0.0.1:{}/health", ports.health);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(DropInError::Client)?;
    loop {
        let healthy = client
            .get(&url)
            .send()
            .await
            .is_ok_and(|r| r.status() == reqwest::StatusCode::OK);
        if healthy {
            return Ok(started.elapsed());
        }
        if !mongot.is_running().await? {
            return Err(DropInError::Exited {
                logs: log_tail(mongot).await,
            });
        }
        if started.elapsed() > HEALTHY_WITHIN {
            return Err(DropInError::Unhealthy {
                logs: log_tail(mongot).await,
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn log_tail(mongot: &Mongot) -> String {
    match mongot.logs().await {
        Ok(output) => {
            let text = format!("{}{}", output.stdout, output.stderr);
            let lines: Vec<&str> = text.lines().collect();
            let skip = lines.len().saturating_sub(20);
            lines.into_iter().skip(skip).collect::<Vec<_>>().join("\n")
        }
        Err(e) => format!("(logs unavailable: {e})"),
    }
}
