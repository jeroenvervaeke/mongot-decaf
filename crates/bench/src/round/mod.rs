//! One round: restore the snapshot, start one binary, build or wait for the index, warm up, run
//! every phase, and collect resources.

mod phases;
mod walks;

use std::collections::BTreeMap;
use std::time::Duration;

use bson::{Bson, Document, doc};
use futures::TryStreamExt;
use mongodb::Collection;
use runner::mongot::{Cleanup, Mongot};
use tokio::time::Instant;

use crate::client::Target;
use crate::datasets::Dataset;
use crate::environment::{self, BenchEnv, MongotError, Running, Snapshot};
use crate::generate::{Pools, Walks};
use crate::load::{Ids, WriteSource};
use crate::results::{RoundResult, Side, Startup};
use crate::workload::{IndexSource, Workload};

/// How long an initial sync may take.
const SYNC_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
/// Ids kept for updates and deletes.
const WRITE_IDS: u64 = 100_000;

/// What one round runs.
pub struct RoundPlan<'a> {
    pub workload: &'a Workload,
    pub dataset: &'a Dataset,
    pub pools: &'a Pools,
    pub pair: u32,
    pub side: Side,
    pub image: &'a str,
    pub snapshot: &'a Snapshot,
    /// The exact top-k for recall, when the workload measures it.
    pub truth: Option<&'a crate::ground_truth::GroundTruth>,
    /// Documents in the snapshot, for documents per second.
    pub documents: u64,
    /// Where writes get their documents.
    pub writes: &'a mut dyn WriteSource,
}

#[derive(Debug, thiserror::Error)]
pub enum RoundError {
    #[error(transparent)]
    Docker(#[from] runner::docker::DockerError),
    #[error(transparent)]
    Snapshot(#[from] environment::SnapshotError),
    #[error("cannot start mongot: {0}")]
    Mongot(#[from] MongotError),
    #[error(transparent)]
    Index(#[from] environment::IndexError),
    #[error(transparent)]
    Sampler(#[from] environment::SamplerError),
    #[error("{0}")]
    Template(#[from] crate::generate::FillError),
    #[error("phase {phase}: {source}")]
    Phase {
        phase: String,
        source: crate::load::PhaseError,
    },
    #[error("cannot read the collection: {0}")]
    Mongo(#[from] mongodb::error::Error),
    #[error("cannot reach the primary: {0}")]
    Primary(#[from] runner::replset::CommandError),
    #[error("pagination walks: {0}")]
    Walks(String),
}

/// Runs one round. mongot's container and volumes are removed afterwards, whatever happens.
pub async fn run_round(env: &mut BenchEnv, plan: RoundPlan<'_>) -> Result<RoundResult, RoundError> {
    let name = match plan.side {
        Side::A => "mongot-a",
        Side::B => "mongot-b",
    };
    let mut mongot = env.create_mongot(name, plan.image).await?;
    let result = Box::pin(run_with(env, &mut mongot, plan)).await;
    let removed = mongot.remove(Cleanup::RemoveAll).await;
    let result = result?;
    removed?;
    Ok(result)
}

async fn run_with(
    env: &mut BenchEnv,
    mongot: &mut Mongot,
    plan: RoundPlan<'_>,
) -> Result<RoundResult, RoundError> {
    env.restore_snapshot(plan.snapshot, mongot).await?;
    let origin = Instant::now();
    let mut running = env
        .start_mongot(mongot, plan.workload.mongot_config.as_ref())
        .await?;
    let mut result = measure(env, mongot, &mut running, plan, origin).await?;
    mongot.stop().await?;
    result.index_bytes = Some(env.data_size(mongot.data_volume()).await?);
    Ok(result)
}

async fn measure(
    env: &mut BenchEnv,
    mongot: &mut Mongot,
    running: &mut Running,
    plan: RoundPlan<'_>,
    origin: Instant,
) -> Result<RoundResult, RoundError> {
    let workload = plan.workload;
    let targets = targets(env, &workload.index.ns).await?;
    let mut result = RoundResult {
        workload: workload.id.clone(),
        pair: plan.pair,
        side: plan.side,
        image: plan.image.to_owned(),
        sync_time_secs: None,
        docs_per_sec: None,
        initial_startup: None,
        phases: BTreeMap::new(),
        resources: None,
        index_bytes: None,
        samples: Vec::new(),
    };
    let sampler = env.sample_resources(mongot.container(), origin).await?;
    match workload.index.from {
        IndexSource::Build => {
            let walks = Walks::default();
            let mut generator = crate::generate::Generator::new(plan.pools, plan.dataset, &walks);
            let mut rng = crate::schedule::seed(&workload.id, plan.pair, "index");
            let definition = generator.document(&workload.index.definition, &mut rng)?;
            let sync_started = Instant::now();
            for target in &targets {
                environment::create_index(
                    &mut running.client,
                    target,
                    &workload.index.name,
                    workload.index.kind,
                    definition.clone(),
                )
                .await?;
            }
            for target in &targets {
                environment::wait_status(
                    &mut running.client,
                    target,
                    &workload.index.name,
                    "READY",
                    SYNC_TIMEOUT,
                )
                .await?;
            }
            let secs = sync_started.elapsed().as_secs_f64();
            result.sync_time_secs = Some(secs);
            result.docs_per_sec = Some(crate::recorder::to_f64(plan.documents) / secs);
        }
        IndexSource::Fixture => {
            for target in &targets {
                environment::wait_status(
                    &mut running.client,
                    target,
                    &workload.index.name,
                    "READY",
                    SYNC_TIMEOUT,
                )
                .await?;
            }
            result.initial_startup = Some(Startup {
                port_open_secs: running.port_open.as_secs_f64(),
                ready_secs: origin.elapsed().as_secs_f64(),
            });
        }
    }
    let first = targets
        .first()
        .cloned()
        .ok_or_else(|| environment::IndexError::NoCollection(workload.index.ns.clone()))?;
    let walks = walks::build(
        running,
        &first,
        workload,
        plan.pools,
        plan.dataset,
        plan.pair,
    )
    .await?;
    let collection = collection(env, &first).await?;
    let mut ids = write_ids(&collection).await?;
    let mut ctx = phases::Context {
        env,
        mongot,
        running,
        target: first,
        collection,
        workload,
        dataset: plan.dataset,
        pools: plan.pools,
        walks: &walks,
        truth: plan.truth,
        pair: plan.pair,
        side: plan.side,
        writes: plan.writes,
        ids: &mut ids,
        sampler: Some(sampler),
        samples: Vec::new(),
        origin,
    };
    ctx.warm_up().await?;
    let measured_from = ctx.now_ms();
    for phase in &workload.phases {
        let (phase_result, samples) = ctx.run(phase).await?;
        result.samples.extend(samples);
        result.phases.insert(phase.name().to_owned(), phase_result);
    }
    let measured_to = ctx.now_ms();
    let samples = ctx.finish_sampling().await?;
    result.resources = environment::summarize(&samples, measured_from, measured_to);
    Ok(result)
}

/// The targets of an index namespace; `db.prefix_*` is every collection `prefix_1` and up.
async fn targets(env: &BenchEnv, ns: &str) -> Result<Vec<Target>, RoundError> {
    let Some(prefix) = ns.strip_suffix('*') else {
        return Ok(vec![env.target(ns).await?]);
    };
    let mut targets = Vec::new();
    for n in 1.. {
        match env.target(&format!("{prefix}{n}")).await {
            Ok(target) => targets.push(target),
            Err(environment::IndexError::NoCollection(_)) if n > 1 => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(targets)
}

async fn collection(env: &BenchEnv, target: &Target) -> Result<Collection<Document>, RoundError> {
    let client = env.replset().primary_client().await?;
    Ok(client.database(&target.db).collection(&target.collection))
}

/// Every k-th `_id` in order, up to [`WRITE_IDS`] of them, for updates and deletes.
async fn write_ids(collection: &Collection<Document>) -> Result<Ids, RoundError> {
    let count = collection.estimated_document_count().await?;
    let stride = (count / WRITE_IDS).max(1);
    let mut cursor = collection
        .find(doc! {})
        .projection(doc! { "_id": 1 })
        .sort(doc! { "_id": 1 })
        .await?;
    let mut ids: Vec<Bson> = Vec::new();
    let mut n: u64 = 0;
    while let Some(document) = cursor.try_next().await? {
        if n.is_multiple_of(stride)
            && let Some(id) = document.get("_id")
        {
            ids.push(id.clone());
        }
        n += 1;
    }
    Ok(Ids::new(ids))
}
