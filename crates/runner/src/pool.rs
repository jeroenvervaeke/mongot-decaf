//! Runs scenarios on several independent environments at once.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::executor::{Outcome, ScenarioResult};
use crate::mongot::Cleanup;
use crate::scenario::Scenario;
use crate::suite::{Suite, SuiteError};

/// How to start each environment of a pool.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    pub prefix: String,
    pub mongod_image: String,
    pub mongot_image: String,
    /// The image for scenarios that use feature flags or hooks, when one with the label exists.
    pub overrides_image: Option<String>,
    pub conformance_dir: PathBuf,
    pub timeout_factor: f64,
    pub on_failure: Cleanup,
    /// A volume every mongot mounts for its coverage data, in coverage runs.
    pub coverage_volume: Option<String>,
}

/// What a pool does with each scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Check,
    /// Two runs, each from a fresh data directory, to compare their goldens.
    Record,
}

/// Whether the pool stops starting scenarios after the first failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnFailure {
    Continue,
    Stop,
}

/// The result of one scenario in a pool.
#[derive(Debug)]
pub enum Report {
    Checked(ScenarioResult),
    Recorded {
        first: ScenarioResult,
        second: ScenarioResult,
    },
}

/// A running pool: reports arrive on `reports` as scenarios finish.
pub struct Running {
    pub reports: mpsc::Receiver<Report>,
    jobs: Vec<JoinHandle<Result<(), SuiteError>>>,
}

impl Running {
    /// Waits for every environment to stop and returns the first error.
    pub async fn finish(self) -> Result<(), PoolError> {
        let mut first = Ok(());
        for job in self.jobs {
            let result = job
                .await
                .map_err(PoolError::Join)
                .and_then(|r| r.map_err(PoolError::Suite));
            if first.is_ok() {
                first = result;
            }
        }
        first
    }
}

/// A job of the pool failed.
#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error(transparent)]
    Suite(#[from] SuiteError),
    #[error("a pool job panicked or was cancelled: {0}")]
    Join(tokio::task::JoinError),
}

/// Starts `jobs` environments and runs the scenarios on them. Scenario `i` runs on job
/// `i mod jobs`, in order, so the same selection always runs the same way.
pub fn run(
    config: &PoolConfig,
    jobs: usize,
    scenarios: Vec<Scenario>,
    mode: Mode,
    on_failure: OnFailure,
) -> Running {
    let jobs = jobs.max(1);
    let (sender, reports) = mpsc::channel(jobs * 2);
    let stop = Arc::new(AtomicBool::new(false));
    let mut assigned: Vec<Vec<Scenario>> = (0..jobs).map(|_| Vec::new()).collect();
    for (i, scenario) in scenarios.into_iter().enumerate() {
        if let Some(slot) = assigned.get_mut(i % jobs) {
            slot.push(scenario);
        }
    }
    let handles = assigned
        .into_iter()
        .enumerate()
        .map(|(i, scenarios)| {
            let mut config = config.clone();
            if jobs > 1 {
                config.prefix = format!("{}-j{i}", config.prefix);
            }
            let job = Job {
                config,
                mode,
                on_failure,
                stop: Arc::clone(&stop),
                sender: sender.clone(),
            };
            tokio::spawn(job.run(scenarios))
        })
        .collect();
    Running {
        reports,
        jobs: handles,
    }
}

struct Job {
    config: PoolConfig,
    mode: Mode,
    on_failure: OnFailure,
    stop: Arc<AtomicBool>,
    sender: mpsc::Sender<Report>,
}

impl Job {
    async fn run(self, scenarios: Vec<Scenario>) -> Result<(), SuiteError> {
        if scenarios.is_empty() {
            return Ok(());
        }
        let c = &self.config;
        let mut suite = Suite::start(
            &c.prefix,
            &c.mongod_image,
            &c.mongot_image,
            c.overrides_image.as_deref(),
            &c.conformance_dir,
            c.timeout_factor,
            c.on_failure,
        )
        .await?;
        suite.mount_coverage(c.coverage_volume.clone());
        let result = self.run_all(&mut suite, scenarios).await;
        let stopped = suite.stop().await;
        result.and(stopped)
    }

    async fn run_all(&self, suite: &mut Suite, scenarios: Vec<Scenario>) -> Result<(), SuiteError> {
        for scenario in scenarios {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let report = match self.mode {
                Mode::Check => Report::Checked(suite.check(&scenario).await?),
                Mode::Record => {
                    let first = suite.record(&scenario).await;
                    let second = suite.record(&scenario).await;
                    Report::Recorded { first, second }
                }
            };
            if self.on_failure == OnFailure::Stop && failed(&report) {
                self.stop.store(true, Ordering::SeqCst);
            }
            if self.sender.send(report).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

fn failed(report: &Report) -> bool {
    let is_failed = |r: &ScenarioResult| matches!(r.outcome, Outcome::Failed(_));
    match report {
        Report::Checked(r) => is_failed(r),
        Report::Recorded { first, second } => is_failed(first) || is_failed(second),
    }
}
