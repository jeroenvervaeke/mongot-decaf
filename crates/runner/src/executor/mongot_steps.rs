use std::time::Duration;

use bson::{Bson, Document, doc};

use super::setup::Readiness;
use super::{Run, StepFailure};
use crate::matcher::{GoldenMode, Matcher, Path};
use crate::mongot::CONFORMANCE_DIR;
use crate::scenario::{ExpectExit, MongotStep, StartExpectFailure, StartOptions};
use crate::template::Template;

/// How long `expectExit` and `startExpectFailure` wait by default.
const EXIT_TIMEOUT_MS: u64 = 30_000;
/// How long `mongot: run` may take.
const RUN_TIMEOUT: Duration = Duration::from_secs(120);

impl Run<'_, '_> {
    pub(super) async fn mongot_step(&mut self, step: &MongotStep) -> Result<Document, StepFailure> {
        match step {
            MongotStep::Restart => {
                self.stop_mongot().await?;
                self.start_mongot(&[]).await?;
            }
            MongotStep::Kill => {
                self.streams.clear();
                self.mongot_mut()?.kill().await.map_err(infra)?;
                self.start_mongot(&[]).await?;
            }
            MongotStep::Stop => {
                return self
                    .stop_mongot()
                    .await
                    .map(|code| doc! { "exitCode": i64::from(code) });
            }
            MongotStep::Start(options) => self.start(options).await?,
            MongotStep::StopAsync => self.mongot()?.signal("SIGTERM").await.map_err(infra)?,
            MongotStep::Signal(signal) => self.mongot()?.signal(signal).await.map_err(infra)?,
            MongotStep::ExpectExit(expect) => return self.expect_exit(expect).await,
            MongotStep::Run(run) => {
                let output = self
                    .mongot()?
                    .run_once(&run.args, RUN_TIMEOUT)
                    .await
                    .map_err(infra)?;
                let code = output
                    .status
                    .ok_or_else(|| infra("mongot was killed by a signal"))?;
                return Ok(
                    doc! { "exitCode": i64::from(code), "stdout": output.stdout, "stderr": output.stderr },
                );
            }
            MongotStep::StartExpectFailure(expect) => {
                return self.start_expect_failure(expect).await;
            }
            MongotStep::ReplaceDataDir(name) => self.replace_data_dir(name).await?,
            MongotStep::RestartWithConfig(overlay) => {
                self.stop_mongot().await?;
                let overlay = crate::render::resolve_yaml_refs(overlay.clone(), &self.captures)
                    .map_err(|e| StepFailure::scenario(e.to_string()))?;
                self.config = self.render_config(Some(overlay))?;
                self.write_conformance_files().await?;
                self.start_mongot(&[]).await?;
            }
        }
        Ok(Document::new())
    }

    pub(super) async fn stop_mongot(&mut self) -> Result<i32, StepFailure> {
        self.streams.clear();
        self.grpc = None;
        self.mongot_mut()?.stop().await.map_err(infra)
    }

    async fn start(&mut self, options: &StartOptions) -> Result<(), StepFailure> {
        let readiness = if options.no_wait {
            Readiness::Running
        } else {
            Readiness::GrpcHandshake
        };
        let placeholders = self.placeholders();
        let extra: Vec<String> = options
            .extra_args
            .iter()
            .flat_map(|a| placeholders.fill_arg(a))
            .collect();
        let args = if options.no_config {
            extra
        } else {
            self.mongot_args(&extra)
        };
        self.start_with_args(args, readiness).await
    }

    async fn expect_exit(&mut self, expect: &ExpectExit) -> Result<Document, StepFailure> {
        let timeout = self.scaled(expect.timeout_ms.unwrap_or(EXIT_TIMEOUT_MS));
        let code = self
            .mongot_mut()?
            .wait_exit(timeout)
            .await
            .map_err(infra)?
            .ok_or_else(|| {
                StepFailure::timeout(format!("mongot did not exit within {timeout:?}"))
            })?;
        self.grpc = None;
        let matcher = Matcher::new(&self.captures, GoldenMode::Record);
        matcher
            .check_number(&expect.exit_code, i64::from(code), &Path::root("exitCode"))
            .map_err(StepFailure::mismatch)?;
        Ok(doc! { "exitCode": i64::from(code) })
    }

    async fn start_expect_failure(
        &mut self,
        expect: &StartExpectFailure,
    ) -> Result<Document, StepFailure> {
        let placeholders = self.placeholders();
        let mut args = vec![
            "--config".to_owned(),
            format!("{CONFORMANCE_DIR}/config.yml"),
        ];
        args.extend(self.flags.iter().cloned());
        args.extend(
            expect
                .extra_args
                .iter()
                .flat_map(|a| placeholders.fill_arg(a)),
        );
        let timeout = self.scaled(expect.timeout_ms.unwrap_or(EXIT_TIMEOUT_MS));
        let mongot = self.mongot_mut()?;
        mongot.set_args(args);
        mongot.start_without_ports().await.map_err(infra)?;
        let code = mongot
            .wait_exit(timeout)
            .await
            .map_err(infra)?
            .ok_or_else(|| {
                StepFailure::timeout(format!("mongot did not fail within {timeout:?}"))
            })?;
        let output = self.mongot()?.logs().await.map_err(infra)?;
        let matcher = Matcher::new(&self.captures, GoldenMode::Record);
        matcher
            .check_number(&expect.exit_code, i64::from(code), &Path::root("exitCode"))
            .map_err(StepFailure::mismatch)?;
        for (key, expected, actual) in [
            ("stdout", &expect.stdout, &output.stdout),
            ("stderr", &expect.stderr, &output.stderr),
        ] {
            if let Some(expected) = expected {
                matcher
                    .check(
                        expected,
                        Some(&Bson::String(actual.clone())),
                        &Path::root(key),
                    )
                    .map_err(StepFailure::mismatch)?;
            }
        }
        if let Some(expected) = &expect.log {
            let all = format!("{}\n{}", output.stdout, output.stderr);
            find_log_line(&matcher, expected, &all)?;
        }
        Ok(doc! { "exitCode": i64::from(code), "stdout": output.stdout, "stderr": output.stderr })
    }
}

/// Finds a JSON log line that matches, or fails with the closest lines.
pub(super) fn find_log_line(
    matcher: &Matcher<'_>,
    expected: &Template,
    output: &str,
) -> Result<Document, StepFailure> {
    let lines = log_lines(output);
    if let Some(found) = lines.iter().find(|line| {
        matcher
            .check(
                expected,
                Some(&Bson::Document((*line).clone())),
                &Path::root("log"),
            )
            .is_ok()
    }) {
        return Ok(found.clone());
    }
    let mut failure = StepFailure::timeout("no log line matches");
    let tail: Vec<String> = output.lines().rev().take(20).map(str::to_owned).collect();
    failure.context = format!(
        "last log lines:\n  {}",
        tail.into_iter().rev().collect::<Vec<_>>().join("\n  ")
    );
    Err(failure)
}

/// The lines of mongot's output that are JSON documents.
pub(super) fn log_lines(output: &str) -> Vec<Document> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|value| match Bson::try_from(value) {
            Ok(Bson::Document(d)) => Some(d),
            _ => None,
        })
        .collect()
}

fn infra(error: impl std::fmt::Display) -> StepFailure {
    StepFailure::infrastructure(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_json_lines() {
        let output = "plain text\n{\"s\":\"ERROR\",\"msg\":\"failed\"}\n{broken";
        assert_eq!(
            log_lines(output),
            vec![doc! {"s": "ERROR", "msg": "failed"}]
        );
    }
}
