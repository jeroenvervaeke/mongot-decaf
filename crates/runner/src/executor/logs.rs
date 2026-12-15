//! `logs`: assert on mongot's JSON log lines.

use std::time::Duration;

use bson::{Bson, Document, doc};

use super::mongot_steps::log_lines;
use super::{Run, StepFailure};
use crate::matcher::{GoldenMode, Matcher, Mismatch, Path};
use crate::scenario::LogsStep;
use crate::template::Template;

/// How long `expectLine` waits by default.
const LINE_TIMEOUT_MS: u64 = 30_000;
const POLL_INTERVAL: Duration = Duration::from_millis(250);

impl Run<'_, '_> {
    pub(super) async fn logs(&mut self, step: &LogsStep) -> Result<Document, StepFailure> {
        match (&step.expect_line, &step.expect_no_line) {
            (Some(expected), None) => {
                let occurrence = step.occurrence.unwrap_or(1);
                let timeout = self.scaled(step.timeout_ms.unwrap_or(LINE_TIMEOUT_MS));
                self.expect_line(step.source.as_deref(), expected, occurrence, timeout)
                    .await
            }
            (None, Some(unexpected)) => {
                self.expect_no_line(step.source.as_deref(), unexpected)
                    .await
            }
            _ => Err(StepFailure::scenario(
                "logs needs either expectLine or expectNoLine",
            )),
        }
    }

    /// Waits until `occurrence` lines match and returns the last of them.
    async fn expect_line(
        &self,
        source: Option<&str>,
        expected: &Template,
        occurrence: usize,
        timeout: Duration,
    ) -> Result<Document, StepFailure> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let text = self.log_text(source).await?;
            let matching = self.matching_lines(expected, &text);
            if let Some(found) = matching.get(occurrence.saturating_sub(1)) {
                return Ok(doc! { "line": found.clone() });
            }
            if tokio::time::Instant::now() >= deadline {
                let mut failure = StepFailure::timeout(format!(
                    "{} of {occurrence} log lines matched within {timeout:?}",
                    matching.len()
                ));
                failure.context = format!("last log lines:\n  {}", tail(&text));
                return Err(failure);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn expect_no_line(
        &self,
        source: Option<&str>,
        unexpected: &Template,
    ) -> Result<Document, StepFailure> {
        let text = self.log_text(source).await?;
        match self.matching_lines(unexpected, &text).first() {
            None => Ok(Document::new()),
            Some(line) => Err(StepFailure::mismatch(Mismatch {
                path: "log".to_owned(),
                reason: "a log line matches expectNoLine".to_owned(),
                actual: Some(Box::new(Bson::Document(line.clone()))),
            })),
        }
    }

    fn matching_lines(&self, expected: &Template, text: &str) -> Vec<Document> {
        let matcher = Matcher::new(&self.captures, GoldenMode::Record);
        log_lines(text)
            .into_iter()
            .filter(|line| {
                matcher
                    .check(
                        expected,
                        Some(&Bson::Document(line.clone())),
                        &Path::root("log"),
                    )
                    .is_ok()
            })
            .collect()
    }

    /// stdout and stderr of the container, or the log file `source` names.
    async fn log_text(&self, source: Option<&str>) -> Result<String, StepFailure> {
        let mongot = self.mongot()?;
        let infra = |e: crate::docker::DockerError| StepFailure::infrastructure(e.to_string());
        match source {
            Some(raw) => {
                let path = self.placeholders().fill(raw);
                Ok(mongot
                    .read_root_file(&path)
                    .await
                    .map_err(infra)?
                    .unwrap_or_default())
            }
            None => {
                let output = mongot.logs().await.map_err(infra)?;
                Ok(format!("{}\n{}", output.stdout, output.stderr))
            }
        }
    }
}

fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().rev().take(20).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join("\n  ")
}
