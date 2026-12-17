//! Runs one scenario: setup, steps, expectations, captures and goldens.

mod client;
mod drop_in;
mod embedding;
mod expect;
mod files;
mod fixture;
mod http;
mod https;
mod logs;
mod mongod;
mod mongot_steps;
mod overrides;
mod result_path;
mod setup;
mod users;
mod wait;

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use bson::Document;

use crate::captures::Captures;
use crate::grpc::{CallStream, GrpcClient};
use crate::matcher::GoldenValues;
use crate::mongot::{Cleanup, Mongot};
use crate::proxy::Proxy;
use crate::replset::ReplicaSet;
use crate::scenario::{Action, Scenario, Step};

pub use drop_in::DropInError;
pub use expect::StepFailure;

/// Everything scenarios run against: one replica set, its proxy, and the images.
pub struct Environment {
    pub replset: ReplicaSet,
    pub proxy: Proxy,
    pub embedding: crate::embedding::Provider,
    /// The address containers use to reach the runner's host.
    pub gateway: String,
    pub mongot_image: String,
    /// The image for scenarios that use feature flags or hooks; `None` when none carries the label.
    pub overrides_image: Option<String>,
    /// Any image with `sh` and `tar`, used to fill volumes.
    pub helper_image: String,
    /// Files of `/conformance/fixtures` every mongot gets, such as the test certificates.
    pub fixtures: Vec<crate::mongot::ConformanceFile>,
    /// `conformance/fixtures`, where `replaceDataDir` finds the fixture archives.
    pub fixtures_dir: std::path::PathBuf,
    /// `base-config.yaml`, with placeholders.
    pub base_config: serde_norway::Value,
    /// Multiplies every `wait` timeout; below 1 in stressed runs.
    pub timeout_factor: f64,
    /// What a failed scenario leaves behind.
    pub on_failure: Cleanup,
    /// Names containers and volumes of this environment.
    pub prefix: String,
    /// The volume every mongot mounts at [`COVERAGE_DIR`], in coverage runs.
    pub coverage_volume: Option<String>,
    scenarios_run: u64,
}

/// What happened to one scenario.
#[derive(Debug)]
pub enum Outcome {
    Passed,
    Failed(StepFailure),
}

/// The result of one scenario run.
#[derive(Debug)]
pub struct ScenarioResult {
    pub id: String,
    pub outcome: Outcome,
    /// Golden values seen, by step index.
    pub goldens: BTreeMap<usize, GoldenValues>,
    pub duration: Duration,
}

/// Golden values recorded for a scenario, by step index, or none when recording.
#[derive(Debug, Clone, Copy)]
pub enum Goldens<'a> {
    Check(&'a BTreeMap<usize, GoldenValues>),
    Record,
}

/// The running services an environment owns.
pub struct Services {
    pub replset: ReplicaSet,
    pub proxy: Proxy,
    pub embedding: crate::embedding::Provider,
    /// The address containers use to reach the runner's host.
    pub gateway: String,
}

impl Environment {
    pub fn new(
        services: Services,
        images: Images,
        base_config: serde_norway::Value,
        fixtures: Vec<crate::mongot::ConformanceFile>,
        fixtures_dir: std::path::PathBuf,
        timeout_factor: f64,
        on_failure: Cleanup,
    ) -> Self {
        let Services {
            replset,
            proxy,
            embedding,
            gateway,
        } = services;
        let prefix = replset.prefix().to_owned();
        Self {
            replset,
            proxy,
            embedding,
            gateway,
            mongot_image: images.mongot,
            overrides_image: images.overrides,
            helper_image: images.helper,
            base_config,
            fixtures,
            fixtures_dir,
            timeout_factor,
            on_failure,
            prefix,
            coverage_volume: None,
            scenarios_run: 0,
        }
    }

    /// Runs one scenario from a reset replica set and a fresh mongot.
    pub async fn run(&mut self, scenario: &Scenario, goldens: Goldens<'_>) -> ScenarioResult {
        let started = Instant::now();
        self.scenarios_run += 1;
        let on_failure = self.on_failure;
        let mut run = Run::new(self, scenario, goldens);
        let outcome = match run.execute().await {
            Ok(()) => Outcome::Passed,
            Err(failure) => Outcome::Failed(run.with_context(failure).await),
        };
        let keep = match outcome {
            Outcome::Passed => Cleanup::RemoveAll,
            Outcome::Failed(_) => on_failure,
        };
        let goldens = std::mem::take(&mut run.recorded);
        run.cleanup(keep).await;
        ScenarioResult {
            id: scenario.id.clone(),
            outcome,
            goldens,
            duration: started.elapsed(),
        }
    }

    /// Runs a fixture recipe, stops mongot and returns its data volume and catalog.
    pub async fn produce_fixture(
        &mut self,
        recipe: &Scenario,
    ) -> Result<crate::fixture::Fixture, StepFailure> {
        let on_failure = self.on_failure;
        let mut run = Run::new(self, recipe, Goldens::Record);
        let produced = match run.execute().await {
            Ok(()) => run.export_fixture().await,
            Err(failure) => Err(failure),
        };
        let produced = match produced {
            Ok(fixture) => Ok(fixture),
            Err(failure) => Err(run.with_context(failure).await),
        };
        let keep = match produced {
            Ok(_) => Cleanup::RemoveAll,
            Err(_) => on_failure,
        };
        run.cleanup(keep).await;
        produced
    }
}

/// The images an environment uses.
#[derive(Debug, Clone)]
pub struct Images {
    pub mongot: String,
    /// The image for scenarios that use feature flags or hooks: one that carries the label.
    pub overrides: Option<String>,
    pub helper: String,
}

/// The JaCoCo agent of a coverage image writes its execution data into this directory.
pub const COVERAGE_DIR: &str = "/coverage";

/// The state of one scenario while it runs.
struct Run<'e, 's> {
    env: &'e mut Environment,
    scenario: &'s Scenario,
    goldens: Goldens<'s>,
    recorded: BTreeMap<usize, GoldenValues>,
    captures: Captures,
    mongot: Option<Mongot>,
    grpc: Option<GrpcClient>,
    streams: HashMap<String, CallStream>,
    /// The rendered config and arguments mongot runs with.
    config: serde_norway::Value,
    flags: Vec<String>,
    next_request_id: i32,
}

impl<'e, 's> Run<'e, 's> {
    fn new(env: &'e mut Environment, scenario: &'s Scenario, goldens: Goldens<'s>) -> Self {
        Self {
            env,
            scenario,
            goldens,
            recorded: BTreeMap::new(),
            captures: Captures::default(),
            mongot: None,
            grpc: None,
            streams: HashMap::new(),
            config: crate::config::empty(),
            flags: Vec::new(),
            next_request_id: 1,
        }
    }

    async fn execute(&mut self) -> Result<(), StepFailure> {
        self.reset_environment().await?;
        self.setup().await?;
        for (index, step) in self.scenario.steps.iter().enumerate() {
            self.step(index, step).await.map_err(|f| f.at(index))?;
        }
        Ok(())
    }

    /// Runs one step and checks its expectation.
    async fn step(&mut self, index: usize, step: &Step) -> Result<(), StepFailure> {
        if let Action::Wait(wait) = &step.action {
            return self.wait(index, wait).await;
        }
        let result = self.act(index, step).await?;
        self.check(index, step, &result)
    }

    /// Runs the action of step `index` and returns its result document.
    async fn act(&mut self, index: usize, step: &Step) -> Result<Document, StepFailure> {
        match &step.action {
            Action::Client(c) => self.client(c).await,
            Action::Mongod(m) => self.mongod(index, m).await,
            Action::Mongot(m) => self.mongot_step(m).await,
            Action::Http(h) => self.http(h).await,
            Action::Wait(_) => Err(StepFailure::unsupported("a wait inside a wait")),
            Action::Embedding(e) => self.embedding(e),
            Action::Files(f) => self.files(f).await,
            Action::Logs(l) => self.logs(l).await,
            Action::Hook(h) => self.hook(h).await,
        }
    }

    async fn reset_environment(&mut self) -> Result<(), StepFailure> {
        self.env.proxy.reset();
        self.env
            .replset
            .reset()
            .await
            .map_err(|e| StepFailure::infrastructure(format!("replica set reset: {e}")))?;
        // The reset restarts members that a failed scenario left stopped.
        self.sync_proxy_upstreams();
        Ok(())
    }

    fn scaled(&self, timeout_ms: u64) -> Duration {
        Duration::from_millis(timeout_ms).mul_f64(self.env.timeout_factor)
    }

    async fn cleanup(mut self, keep: Cleanup) {
        self.streams.clear();
        if let Some(mongot) = self.mongot.take()
            && let Err(e) = mongot.remove(keep).await
        {
            tracing::warn!(error = %e, "cannot remove mongot");
        }
        self.env.proxy.reset();
    }
}

/// How many characters of one log line or command a failure report shows.
const REPORT_LINE_CHARS: usize = 400;

fn shorten(line: &str) -> String {
    match line.char_indices().nth(REPORT_LINE_CHARS) {
        Some((end, _)) => format!("{}...", line.get(..end).unwrap_or(line)),
        None => line.to_owned(),
    }
}

/// How many recorded commands and log lines a failure report shows.
const REPORT_COMMANDS: usize = 15;
const REPORT_LOG_LINES: usize = 30;

impl Run<'_, '_> {
    /// Adds the proxy recording and mongot's log tail to a failure.
    async fn with_context(&self, mut failure: StepFailure) -> StepFailure {
        let mut context = std::mem::take(&mut failure.context);
        let commands: Vec<String> = self
            .env
            .proxy
            .tail(REPORT_COMMANDS)
            .iter()
            .map(|r| {
                shorten(&format!(
                    "#{} m{} conn{} {}",
                    r.seq,
                    r.member + 1,
                    r.connection,
                    crate::proxy::wire::strip_envelope(&r.command)
                ))
            })
            .collect();
        context.push_str(&format!(
            "\nlast commands mongot sent:\n  {}",
            commands.join("\n  ")
        ));
        if let Some(mongot) = &self.mongot {
            match mongot.logs().await {
                Ok(output) => {
                    let all = format!("{}{}", output.stdout, output.stderr);
                    let lines: Vec<&str> = all.lines().collect();
                    let tail: Vec<String> = lines
                        .get(lines.len().saturating_sub(REPORT_LOG_LINES)..)
                        .unwrap_or_default()
                        .iter()
                        .map(|line| shorten(line))
                        .collect();
                    context.push_str(&format!(
                        "\nmongot log tail ({}):\n  {}",
                        mongot.container(),
                        tail.join("\n  ")
                    ));
                }
                Err(e) => context.push_str(&format!("\nmongot logs unavailable: {e}")),
            }
        }
        failure.context = context.trim_start().to_owned();
        failure
    }
}
