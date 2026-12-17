//! The phases of a round: fixed-rate load, ramps and restarts.

use std::time::Duration;

use bson::Document;
use mongodb::Collection;
use runner::mongot::Mongot;
use tokio::time::Instant;

use super::RoundError;
use crate::client::Target;
use crate::correctness::Sample;
use crate::datasets::Dataset;
use crate::environment::{self, BenchEnv, ResourceSample, ResourceSampler, Running};
use crate::generate::{Generator, Pools, Walks};
use crate::ground_truth::{GroundTruth, recall};
use crate::load::{self, Ids, PhaseContext, PhaseOutcome, VISIBILITY, WRITES, WriteSource};
use crate::ramp::RampSearch;
use crate::recorder::{ALL_CLASSES, ErrorKind, to_f64};
use crate::results::{PhaseResult, RampStep, Side, Startup};
use crate::schedule::seed;
use crate::workload::{Action, Load, Phase, Ramp, Workload};

/// Errors above this fraction put a ramp step over budget.
const RAMP_ERROR_LIMIT: f64 = 0.01;
/// How long a restarted mongot may take to be READY.
const RESTART_TIMEOUT: Duration = Duration::from_secs(3600);

/// Everything a round's phases share.
pub(super) struct Context<'a, 'p> {
    pub env: &'a mut BenchEnv,
    pub mongot: &'a mut Mongot,
    pub running: &'a mut Running,
    pub target: Target,
    pub collection: Collection<Document>,
    pub workload: &'a Workload,
    pub dataset: &'a Dataset,
    pub pools: &'a Pools,
    pub walks: &'a Walks,
    pub truth: Option<&'a GroundTruth>,
    pub pair: u32,
    pub side: Side,
    pub writes: &'p mut dyn WriteSource,
    pub ids: &'a mut Ids,
    /// The sampler of the current container.
    pub sampler: Option<ResourceSampler>,
    /// Samples of containers replaced by a restart.
    pub samples: Vec<ResourceSample>,
    /// Where sample times count from.
    pub origin: Instant,
}

impl Context<'_, '_> {
    /// Runs the warm-up, which is never measured.
    pub async fn warm_up(&mut self) -> Result<(), RoundError> {
        if let Some(warmup) = &self.workload.warmup {
            self.load("warmup", &warmup.load, warmup.duration, None)
                .await?;
        }
        Ok(())
    }

    /// The current time on the samples' clock.
    pub fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Runs one phase.
    pub async fn run(&mut self, phase: &Phase) -> Result<(PhaseResult, Vec<Sample>), RoundError> {
        match phase {
            Phase::Fixed {
                name,
                duration,
                load,
                until,
            } => {
                let outcome = self.load(name, load, *duration, until.as_ref()).await?;
                Ok(fixed_result(outcome, self.truth))
            }
            Phase::Ramp { name, ramp, load } => {
                Ok((self.ramp(name, *ramp, load).await?, Vec::new()))
            }
            Phase::Action { action, .. } => Ok((self.restart(*action).await?, Vec::new())),
        }
    }

    /// Stops the sampler and returns every sample of the round.
    pub async fn finish_sampling(mut self) -> Result<Vec<ResourceSample>, RoundError> {
        self.stop_sampler().await?;
        Ok(self.samples)
    }

    async fn stop_sampler(&mut self) -> Result<(), RoundError> {
        if let Some(sampler) = self.sampler.take() {
            self.samples.extend(sampler.stop().await?);
        }
        Ok(())
    }

    async fn ramp(
        &mut self,
        name: &str,
        ramp: Ramp,
        load: &Load,
    ) -> Result<PhaseResult, RoundError> {
        let mut search = RampSearch::new(ramp);
        let mut result = PhaseResult::default();
        while let Some(rate) = search.next_rate() {
            let step_name = format!("{name}@{rate}");
            let outcome = self
                .load_at(
                    &step_name,
                    load,
                    Duration::from_secs(ramp.step_sec),
                    None,
                    Some(rate),
                )
                .await?;
            let summaries = outcome.queries.recorder.summaries();
            let all = summaries.get(ALL_CLASSES);
            let p99_ms = all.map_or(f64::INFINITY, |s| to_f64(s.p99_us) / 1000.0);
            let error_rate = all.map_or(1.0, crate::recorder::ClassSummary::error_rate);
            let shed =
                all.is_some_and(|s| s.errors.get(&ErrorKind::Shed).copied().unwrap_or(0) > 0);
            if shed && result.shedding_from.is_none() {
                result.shedding_from = Some(rate);
            }
            let within_budget = p99_ms <= ramp.budget_ms && error_rate <= RAMP_ERROR_LIMIT;
            result.steps.push(RampStep {
                rate,
                p99_ms,
                error_rate,
                within_budget,
            });
            search.record(rate, within_budget);
        }
        result.max_rate = search.result();
        Ok(result)
    }

    /// Restarts or kills mongot, starts it again and measures the time to the port and to READY.
    async fn restart(&mut self, action: Action) -> Result<PhaseResult, RoundError> {
        self.stop_sampler().await?;
        match action {
            Action::Restart => {
                self.mongot.stop().await?;
            }
            Action::Kill => self.mongot.kill().await?,
        }
        let started = Instant::now();
        *self.running = self
            .env
            .start_mongot(self.mongot, self.workload.mongot_config.as_ref())
            .await?;
        self.sampler = Some(
            self.env
                .sample_resources(self.mongot.container(), self.origin)
                .await?,
        );
        environment::wait_status(
            &mut self.running.client,
            &self.target,
            &self.workload.index.name,
            "READY",
            RESTART_TIMEOUT,
        )
        .await?;
        Ok(PhaseResult {
            startup: Some(Startup {
                port_open_secs: self.running.port_open.as_secs_f64(),
                ready_secs: started.elapsed().as_secs_f64(),
            }),
            ..PhaseResult::default()
        })
    }

    async fn load(
        &mut self,
        name: &str,
        load: &Load,
        duration: Duration,
        until: Option<&crate::workload::Until>,
    ) -> Result<PhaseOutcome, RoundError> {
        self.load_at(name, load, duration, until, None).await
    }

    async fn load_at(
        &mut self,
        name: &str,
        load: &Load,
        duration: Duration,
        until: Option<&crate::workload::Until>,
        rate: Option<f64>,
    ) -> Result<PhaseOutcome, RoundError> {
        let id = &self.workload.id;
        let mut generator = Generator::new(self.pools, self.dataset, self.walks);
        let mix = load
            .queries
            .as_ref()
            .and_then(|q| self.workload.mixes.get(&q.mix))
            .map(Vec::as_slice);
        // Phases with concurrent writes are not sampled: the data differs between rounds.
        let sample = if load.writes.is_some() {
            0.0
        } else {
            self.workload.correctness_sample
        };
        let side = match self.side {
            Side::A => "a",
            Side::B => "b",
        };
        let ctx = PhaseContext {
            client: &self.running.client,
            target: &self.target,
            collection: self.collection.clone(),
            index: &self.workload.index.name,
            mix,
            generator: &mut generator,
            query_rng: seed(id, self.pair, &format!("{name}/queries")),
            arrival_rng: seed(id, self.pair, &format!("{name}/arrivals")),
            write_rng: seed(id, self.pair, &format!("{name}/writes")),
            writes: self.writes,
            ids: self.ids,
            sample,
            recall: self.truth.is_some(),
            probe_prefix: format!("pz{}{side}{}", self.pair, name.len()),
        };
        load::run_phase(ctx, load, duration, until, rate)
            .await
            .map_err(|source| RoundError::Phase {
                phase: name.to_owned(),
                source,
            })
    }
}

fn fixed_result(outcome: PhaseOutcome, truth: Option<&GroundTruth>) -> (PhaseResult, Vec<Sample>) {
    let classes = outcome.queries.recorder.summaries();
    let completed = classes.get(ALL_CLASSES).map_or(0, |s| s.count);
    let secs = outcome.elapsed.as_secs_f64();
    let result = PhaseResult {
        throughput: (completed > 0 && secs > 0.0).then(|| to_f64(completed) / secs),
        classes,
        visibility: outcome.probe.summaries().remove(VISIBILITY),
        writes: outcome.writes.summaries().remove(WRITES),
        ready_after_secs: outcome.ready_after.map(|d| d.as_secs_f64()),
        recall: truth
            .map(|t| recall(t, &outcome.queries.recall))
            .unwrap_or_default(),
        ..PhaseResult::default()
    };
    (result, outcome.queries.samples)
}
