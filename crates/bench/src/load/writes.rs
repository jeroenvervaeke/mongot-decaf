//! Concurrent writes to the workload's collection at a fixed rate, open loop, and the probe that
//! measures how long until a write is searchable.

use std::sync::Arc;
use std::time::Duration;

use bson::{Document, doc, oid::ObjectId};
use mongodb::Collection;
use mongodb::options::{Acknowledgment, WriteConcern};
use rand::Rng;
use rand_chacha::ChaCha8Rng;
use runner::grpc::GrpcClient;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::client::{Command, Query, Target};
use crate::recorder::{ErrorKind, Recorder};
use crate::workload::WriteKind;

/// How often the probe queries for its token.
const PROBE_POLL: Duration = Duration::from_millis(10);
/// How long the probe waits before it counts an error.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// The class of probe latencies in the recorder.
pub const VISIBILITY: &str = "visibility";
/// The class of write latencies in the recorder.
pub const WRITES: &str = "writes";

/// Where written documents come from.
pub trait WriteSource: Send {
    /// A new document, without `_id`.
    fn document(&mut self) -> Document;
    /// The `$set` of an update.
    fn update(&mut self) -> Document;
}

/// The ids writes may update or delete; inserts add to them.
pub struct Ids {
    ids: Vec<bson::Bson>,
}

impl Ids {
    pub fn new(ids: Vec<bson::Bson>) -> Self {
        Self { ids }
    }

    fn pick(&self, rng: &mut ChaCha8Rng) -> Option<bson::Bson> {
        if self.ids.is_empty() {
            return None;
        }
        self.ids.get(rng.random_range(0..self.ids.len())).cloned()
    }

    fn remove(&mut self, id: &bson::Bson) {
        if let Some(i) = self.ids.iter().position(|x| x == id) {
            self.ids.swap_remove(i);
        }
    }
}

/// One write, chosen and filled before it is sent.
enum Write {
    Insert(Document),
    Update(bson::Bson, Document),
    Delete(bson::Bson),
}

/// Writes at `rate` per second until `stop` turns true.
pub async fn run_writes(
    collection: Collection<Document>,
    kind: WriteKind,
    rate: f64,
    source: &mut dyn WriteSource,
    ids: &mut Ids,
    rng: &mut ChaCha8Rng,
    mut stop: watch::Receiver<bool>,
) -> Recorder {
    let mut recorder = Recorder::default();
    let mut tasks: JoinSet<Result<Duration, mongodb::error::Error>> = JoinSet::new();
    let gap = Duration::from_secs_f64(1.0 / rate.max(f64::MIN_POSITIVE));
    let start = Instant::now();
    let mut next = start;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(next) => {}
            _changed = stop.wait_for(|stop| *stop) => break,
        }
        while let Some(done) = tasks.try_join_next() {
            record_write(&mut recorder, done);
        }
        let scheduled = next;
        next += gap;
        let Some(write) = choose(kind, source, ids, rng) else {
            continue;
        };
        let collection = collection.clone();
        tasks.spawn(async move {
            match write {
                Write::Insert(document) => collection.insert_one(document).await.map(drop)?,
                Write::Update(id, set) => collection
                    .update_one(doc! { "_id": id }, doc! { "$set": set })
                    .await
                    .map(drop)?,
                Write::Delete(id) => collection.delete_one(doc! { "_id": id }).await.map(drop)?,
            }
            Ok(scheduled.elapsed())
        });
    }
    while let Some(done) = tasks.join_next().await {
        record_write(&mut recorder, done);
    }
    recorder
}

/// Inserts a document with a unique token at `rate` per second and measures the time from the
/// majority acknowledgement until a query on `probe` finds it.
pub async fn run_probe(
    collection: Collection<Document>,
    client: &GrpcClient,
    target: &Target,
    index: &str,
    rate: f64,
    token_prefix: &str,
    mut stop: watch::Receiver<bool>,
) -> Recorder {
    let recorder = Arc::new(Mutex::new(Recorder::default()));
    let mut tasks = JoinSet::new();
    let gap = Duration::from_secs_f64(1.0 / rate.max(f64::MIN_POSITIVE));
    let collection = collection.clone_with_type::<Document>();
    let majority = WriteConcern::builder().w(Acknowledgment::Majority).build();
    let mut next = Instant::now();
    let mut seq: u64 = 0;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(next) => {}
            _changed = stop.wait_for(|stop| *stop) => break,
        }
        next += gap;
        seq += 1;
        let token = format!("{token_prefix}x{seq}");
        let probe = Probe {
            collection: collection.clone(),
            majority: majority.clone(),
            client: client.clone(),
            target: target.clone(),
            index: index.to_owned(),
            token,
            recorder: Arc::clone(&recorder),
        };
        tasks.spawn(probe.run());
    }
    while tasks.join_next().await.is_some() {}
    let recorder = recorder.lock().await;
    recorder.clone()
}

struct Probe {
    collection: Collection<Document>,
    majority: WriteConcern,
    client: GrpcClient,
    target: Target,
    index: String,
    token: String,
    recorder: Arc<Mutex<Recorder>>,
}

impl Probe {
    async fn run(mut self) {
        let insert = self
            .collection
            .insert_one(doc! { "_id": ObjectId::new(), "probe": &self.token })
            .write_concern(self.majority.clone())
            .await;
        if insert.is_err() {
            self.recorder
                .lock()
                .await
                .error(VISIBILITY, ErrorKind::Failed);
            return;
        }
        let acknowledged = Instant::now();
        let command = Command::Search {
            query: doc! { "index": &self.index, "text": { "query": &self.token, "path": "probe" } },
            limit: 1,
            sequence_tokens: false,
        };
        loop {
            if let Ok((query, batch)) = Query::start(&mut self.client, &self.target, &command).await
            {
                let found = !batch.documents.is_empty();
                if let Err(e) = query.finish(batch.cursor_id).await {
                    tracing::debug!(error = %e, "probe killCursors failed");
                }
                if found {
                    self.recorder
                        .lock()
                        .await
                        .latency(VISIBILITY, acknowledged.elapsed());
                    return;
                }
            }
            if acknowledged.elapsed() > PROBE_TIMEOUT {
                self.recorder
                    .lock()
                    .await
                    .error(VISIBILITY, ErrorKind::Timeout);
                return;
            }
            tokio::time::sleep(PROBE_POLL).await;
        }
    }
}

fn choose(
    kind: WriteKind,
    source: &mut dyn WriteSource,
    ids: &mut Ids,
    rng: &mut ChaCha8Rng,
) -> Option<Write> {
    let kind = match kind {
        WriteKind::Mixed => match rng.random_range(0..10) {
            0..=4 => WriteKind::Insert,
            5..=8 => WriteKind::Update,
            _ => WriteKind::Delete,
        },
        WriteKind::Insert | WriteKind::Update | WriteKind::Delete => kind,
    };
    match kind {
        WriteKind::Insert => {
            let id = bson::Bson::ObjectId(ObjectId::from_bytes(rng.random()));
            let mut document = doc! { "_id": id.clone() };
            document.extend(source.document());
            ids.ids.push(id);
            Some(Write::Insert(document))
        }
        WriteKind::Update => Some(Write::Update(ids.pick(rng)?, source.update())),
        WriteKind::Delete => {
            let id = ids.pick(rng)?;
            ids.remove(&id);
            Some(Write::Delete(id))
        }
        WriteKind::Mixed => None,
    }
}

fn record_write(
    recorder: &mut Recorder,
    done: Result<Result<Duration, mongodb::error::Error>, tokio::task::JoinError>,
) {
    match done {
        Ok(Ok(latency)) => recorder.latency(WRITES, latency),
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "write failed");
            recorder.error(WRITES, ErrorKind::Failed);
        }
        Err(e) => {
            tracing::warn!(error = %e, "a write task failed");
            recorder.error(WRITES, ErrorKind::Failed);
        }
    }
}
