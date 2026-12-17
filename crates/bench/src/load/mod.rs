//! The load of one phase: queries, writes, the visibility probe and a second index build, run
//! together until the phase ends.

pub mod queries;
pub mod writes;

use std::time::Duration;

use bson::Document;
use mongodb::Collection;
use rand_chacha::ChaCha8Rng;
use runner::grpc::GrpcClient;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::client::Target;
use crate::environment::{IndexError, index_status};
use crate::generate::{FillError, Generator};
use crate::recorder::Recorder;
use crate::schedule::{Arrivals, ScheduleError};
use crate::workload::{Load, MixEntry, Until};

pub use queries::{QueryOutcome, QueryPlan, RecallHit};
pub use writes::{Ids, VISIBILITY, WRITES, WriteSource};

/// How often an `until` phase checks its index.
const UNTIL_POLL: Duration = Duration::from_secs(1);

/// What a phase needs besides its load.
pub struct PhaseContext<'a, 'g> {
    pub client: &'a GrpcClient,
    pub target: &'a Target,
    pub collection: Collection<Document>,
    pub index: &'a str,
    pub mix: Option<&'a [MixEntry]>,
    pub generator: &'a mut Generator<'g>,
    pub query_rng: ChaCha8Rng,
    pub arrival_rng: ChaCha8Rng,
    pub write_rng: ChaCha8Rng,
    pub writes: &'a mut dyn WriteSource,
    pub ids: &'a mut Ids,
    pub sample: f64,
    pub recall: bool,
    pub probe_prefix: String,
}

/// What a phase recorded.
#[derive(Debug, Default)]
pub struct PhaseOutcome {
    pub queries: QueryOutcome,
    pub writes: Recorder,
    pub probe: Recorder,
    /// How long the phase ran.
    pub elapsed: Duration,
    /// For an `until` phase: when the index was READY, from the phase start.
    pub ready_after: Option<Duration>,
}

#[derive(Debug, thiserror::Error)]
pub enum PhaseError {
    #[error(transparent)]
    Fill(#[from] FillError),
    #[error(transparent)]
    Schedule(#[from] ScheduleError),
    #[error("index {name} was not READY within {max:?}")]
    Until { name: String, max: Duration },
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error("createIndex definition: {0}")]
    Template(#[from] crate::query::TemplateError),
}

/// Runs `load` for `duration`, and for an `until` phase on until the index is READY. A query
/// rate of `rate_override` replaces the load's rate, for ramp steps.
pub async fn run_phase(
    ctx: PhaseContext<'_, '_>,
    load: &Load,
    duration: Duration,
    until: Option<&Until>,
    rate_override: Option<f64>,
) -> Result<PhaseOutcome, PhaseError> {
    let PhaseContext {
        client,
        target,
        collection,
        index,
        mix,
        generator,
        mut query_rng,
        arrival_rng,
        mut write_rng,
        writes,
        ids,
        sample,
        recall,
        probe_prefix,
    } = ctx;
    let longest = until.map_or(duration, |u| duration.max(Duration::from_secs(u.max_sec)));
    let (stop_tx, stop_rx) = watch::channel(false);
    let started = Instant::now();
    if let Some(create) = &load.create_index {
        let definition = crate::query::QueryTemplate::parse(&create.definition)?;
        let definition = generator.document(&definition, &mut query_rng)?;
        let mut creator = client.clone();
        crate::environment::create_index(
            &mut creator,
            target,
            &create.name,
            crate::workload::IndexType::Search,
            definition,
        )
        .await?;
    }
    let queries = async {
        match (&load.queries, mix) {
            (Some(q), Some(entries)) => {
                let rate = rate_override.or(q.rate).unwrap_or(0.0);
                let weights: Vec<u32> = entries.iter().map(|e| e.weight).collect();
                let arrivals = Arrivals::new(arrival_rng, rate, longest, &weights)?;
                let plan = QueryPlan {
                    entries,
                    target: target.clone(),
                    drain: q.drain_cursor,
                    sample,
                    recall,
                };
                Ok::<_, PhaseError>(
                    queries::run(
                        client,
                        &plan,
                        generator,
                        &mut query_rng,
                        arrivals,
                        stop_rx.clone(),
                    )
                    .await?,
                )
            }
            _none => Ok(QueryOutcome::default()),
        }
    };
    let write_load = async {
        match &load.writes {
            Some(w) => {
                writes::run_writes(
                    collection.clone(),
                    w.kind,
                    w.rate,
                    writes,
                    ids,
                    &mut write_rng,
                    stop_rx.clone(),
                )
                .await
            }
            None => Recorder::default(),
        }
    };
    let probe = async {
        match &load.probe {
            Some(p) => {
                writes::run_probe(
                    collection.clone(),
                    client,
                    target,
                    index,
                    p.rate,
                    &probe_prefix,
                    stop_rx.clone(),
                )
                .await
            }
            None => Recorder::default(),
        }
    };
    let timer = async {
        tokio::time::sleep(duration).await;
        let ready = match until {
            None => Ok(None),
            Some(u) => wait_ready(client, target, u, started).await.map(Some),
        };
        if stop_tx.send(true).is_err() {
            tracing::debug!("every load task ended before the phase");
        }
        ready
    };
    let (queries, writes, probe, ready) = tokio::join!(queries, write_load, probe, timer);
    Ok(PhaseOutcome {
        queries: queries?,
        writes,
        probe,
        elapsed: started.elapsed(),
        ready_after: ready?,
    })
}

async fn wait_ready(
    client: &GrpcClient,
    target: &Target,
    until: &Until,
    started: Instant,
) -> Result<Duration, PhaseError> {
    let max = Duration::from_secs(until.max_sec);
    let mut client = client.clone();
    loop {
        if let Ok(status) = index_status(&mut client, target, &until.index_ready).await
            && status == "READY"
        {
            return Ok(started.elapsed());
        }
        if started.elapsed() > max {
            return Err(PhaseError::Until {
                name: until.index_ready.clone(),
                max,
            });
        }
        tokio::time::sleep(UNTIL_POLL).await;
    }
}
