//! Open-loop query load: each arrival is sent at its scheduled time whether earlier replies are
//! back or not, and its latency counts from the scheduled time.

use std::sync::Arc;

use rand_chacha::ChaCha8Rng;
use runner::grpc::GrpcClient;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::client::{Batch, Command, Query, QueryError, Target};
use crate::correctness::{Hit, Sample};
use crate::generate::{FillError, Generator};
use crate::recorder::{ErrorKind, Recorder};
use crate::schedule::{Arrivals, sampled};
use crate::workload::{MixEntry, QueryBody};

/// Drains in flight at most; an arrival beyond that is dropped.
const MAX_DRAINS: usize = 50;

/// What one query phase sends.
pub struct QueryPlan<'a> {
    pub entries: &'a [MixEntry],
    pub target: Target,
    pub drain: bool,
    /// Fraction of requests whose replies are kept for the correctness comparison.
    pub sample: f64,
    /// Whether the ids of every vector query are kept for recall.
    pub recall: bool,
}

/// The ids one vector query returned, for recall.
#[derive(Debug, Clone)]
pub struct RecallHit {
    pub class: String,
    pub vector: usize,
    pub ids: Vec<bson::Bson>,
}

/// What a query phase recorded.
#[derive(Debug, Default)]
pub struct QueryOutcome {
    pub recorder: Recorder,
    pub samples: Vec<Sample>,
    pub recall: Vec<RecallHit>,
    pub sent: u64,
}

/// Sends every arrival until the arrivals end or `stop` turns true.
pub async fn run(
    client: &GrpcClient,
    plan: &QueryPlan<'_>,
    generator: &mut Generator<'_>,
    rng: &mut ChaCha8Rng,
    arrivals: Arrivals,
    mut stop: watch::Receiver<bool>,
) -> Result<QueryOutcome, FillError> {
    let drains = Arc::new(Semaphore::new(MAX_DRAINS));
    let mut tasks: JoinSet<TaskResult> = JoinSet::new();
    let mut outcome = QueryOutcome::default();
    let start = Instant::now();
    for arrival in arrivals {
        let Some(entry) = plan.entries.get(arrival.entry) else {
            continue;
        };
        let command = command(entry, generator, rng)?;
        let vector = generator.last_vector().filter(|_| plan.recall);
        let scheduled = start + arrival.at;
        tokio::select! {
            () = tokio::time::sleep_until(scheduled) => {}
            _changed = stop.wait_for(|stop| *stop) => break,
        }
        while let Some(done) = tasks.try_join_next() {
            collect(&mut outcome, done);
        }
        outcome.sent += 1;
        let permit = if plan.drain {
            match Arc::clone(&drains).try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_full) => {
                    outcome.recorder.error(&entry.class, ErrorKind::Dropped);
                    continue;
                }
            }
        } else {
            None
        };
        let keep = comparable(entry) && sampled(arrival.seq, plan.sample);
        let task = Task {
            client: client.clone(),
            target: plan.target.clone(),
            class: entry.class.clone(),
            command,
            scheduled,
            drain: plan.drain,
            keep: keep.then_some(arrival.seq),
            vector,
        };
        tasks.spawn(async move {
            let result = task.run().await;
            drop(permit);
            result
        });
    }
    while let Some(done) = tasks.join_next().await {
        collect(&mut outcome, done);
    }
    Ok(outcome)
}

/// Fills a mix entry's template into a command.
pub fn command(
    entry: &MixEntry,
    generator: &mut Generator<'_>,
    rng: &mut ChaCha8Rng,
) -> Result<Command, FillError> {
    Ok(match &entry.body {
        QueryBody::Search(template) => Command::Search {
            query: generator.document(template, rng)?,
            limit: entry.limit,
            sequence_tokens: false,
        },
        QueryBody::Vector(template) => Command::Vector {
            fields: generator.document(template, rng)?,
        },
    })
}

/// Text and exact vector queries are compared; approximate vector queries are judged by recall.
fn comparable(entry: &MixEntry) -> bool {
    match &entry.body {
        QueryBody::Search(_) => true,
        QueryBody::Vector(template) => template.get("exact").is_some_and(|e| {
            matches!(
                e,
                crate::query::QueryTemplate::Scalar(bson::Bson::Boolean(true))
            )
        }),
    }
}

struct Task {
    client: GrpcClient,
    target: Target,
    class: String,
    command: Command,
    scheduled: Instant,
    drain: bool,
    keep: Option<u64>,
    vector: Option<usize>,
}

struct TaskResult {
    recorder: Recorder,
    sample: Option<Sample>,
    recall: Option<RecallHit>,
}

impl Task {
    async fn run(mut self) -> TaskResult {
        let mut recorder = Recorder::default();
        let mut sample = None;
        let mut recall = None;
        match Query::start(&mut self.client, &self.target, &self.command).await {
            Err(e) => recorder.error(&self.class, error_kind(&e)),
            Ok((query, batch)) => {
                recorder.latency(&self.class, self.scheduled.elapsed());
                recall = self.vector.map(|vector| RecallHit {
                    class: self.class.clone(),
                    vector,
                    ids: batch
                        .documents
                        .iter()
                        .filter_map(|d| d.get("_id").cloned())
                        .collect(),
                });
                sample = self.keep.map(|seq| Sample {
                    seq,
                    class: self.class.clone(),
                    hits: batch.documents.iter().map(Hit::of).collect(),
                    meta: batch.meta.clone(),
                });
                self.after_first(query, batch, &mut recorder).await;
            }
        }
        TaskResult {
            recorder,
            sample,
            recall,
        }
    }

    /// Drains the cursor and times each batch, or closes it.
    async fn after_first(&self, mut query: Query, first: Batch, recorder: &mut Recorder) {
        let mut cursor = first.cursor_id;
        if self.drain {
            let class = format!("{}.getMore", self.class);
            while cursor != 0 {
                let sent = Instant::now();
                match query.get_more(cursor).await {
                    Ok(batch) => {
                        recorder.latency(&class, sent.elapsed());
                        cursor = batch.cursor_id;
                    }
                    Err(e) => {
                        recorder.error(&class, error_kind(&e));
                        return;
                    }
                }
            }
        }
        if let Err(e) = query.finish(cursor).await {
            tracing::debug!(error = %e, "killCursors failed");
        }
    }
}

fn collect(outcome: &mut QueryOutcome, done: Result<TaskResult, tokio::task::JoinError>) {
    match done {
        Ok(result) => {
            outcome.recorder.merge(&result.recorder);
            outcome.samples.extend(result.sample);
            outcome.recall.extend(result.recall);
        }
        Err(e) => tracing::warn!(error = %e, "a query task failed"),
    }
}

fn error_kind(error: &QueryError) -> ErrorKind {
    match error {
        QueryError::Shed(_) => ErrorKind::Shed,
        QueryError::Timeout(_) => ErrorKind::Timeout,
        QueryError::Failed(message) => {
            tracing::debug!(message, "query failed");
            ErrorKind::Failed
        }
    }
}
