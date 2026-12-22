//! The durable state of one index: the documents it holds and how far replication got.
//!
//! Both live in one redb file. Changes go into a write transaction that stays open until the
//! next commit, which stores the position with them. A crash or a stop drops the open
//! transaction, so after a restart the documents and the position always belong together, as
//! an index and its commit user data do in the reference.
//!
//! A commit also saves the index in files next to the store, and names them in the same
//! transaction, so a restart reads the segments of the index back with the position they belong
//! to. Without them, or when one cannot be read, the stored documents are indexed again.
//!
//! Writing and committing happen on a thread of their own: a commit waits for the disk, up to
//! seconds after a large initial sync, and replication goes on in the meantime.

use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use anyhow::Result;
use bson::{Bson, Document, Timestamp};
use redb::{Database, ReadableTable, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, oneshot};

use crate::engine::{Engine, Files, Saved, id_key};
use crate::log::crash;
use crate::metrics::index::INDEXES;
use crate::panics;

/// Source documents by document number. Numbers grow, so a restart loads the documents in the
/// order in which they were indexed; that order decides between equal scores.
const DOCUMENTS: TableDefinition<u64, &[u8]> = TableDefinition::new("documents");
/// The number of each document by its `_id`, in bytes that compare.
const NUMBERS: TableDefinition<&[u8], u64> = TableDefinition::new("numbers");
/// How many bytes of changes may wait for the disk before replication has to wait too.
const MAX_WAITING_BYTES: usize = 64 << 20;
/// How many documents `open` hands over at once.
const LOADED_DOCUMENTS: usize = 8192;
const POSITION: TableDefinition<(), &[u8]> = TableDefinition::new("position");
/// What is saved of the index in files, for the committed position.
const SAVED: TableDefinition<(), &[u8]> = TableDefinition::new("saved");

/// Where a collection scan continues.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ScanPosition {
    /// The last `postBatchResumeToken` of a natural-order scan; empty before the first batch.
    Natural(Document),
    /// The last `_id` an `_id`-order scan read; `MinKey` before the first batch.
    Id(Bson),
}

/// What a commit records about replication (`IndexCommitUserData`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Position {
    /// The time up to which the change stream was applied, and where the scan continues.
    InitialSync(Timestamp, ScanPosition),
    /// The collection's name and the change stream token to continue after.
    Steady(String, Document),
    /// Why the index exceeded a limit.
    Exceeded(String),
    CollectionNotFound,
    Dropped,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    /// What the store was made for: the documents of another index, or of an earlier definition
    /// of this one, must not be read.
    identity: String,
    position: Option<Position>,
}

/// One change to the stored documents, encoded.
pub enum Write {
    Upsert { key: Vec<u8>, document: Vec<u8> },
    Delete { key: Vec<u8> },
}

impl Write {
    pub fn upsert(document: &Document) -> Result<Self> {
        Ok(Self::Upsert { key: id_key(document.get("_id").unwrap_or(&Bson::Null)), document: bson::serialize_to_vec(document)? })
    }

    pub fn delete(id: &Bson) -> Self {
        Self::Delete { key: id_key(id) }
    }

    pub fn bytes(&self) -> usize {
        match self {
            Self::Upsert { key, document } => key.len() + document.len(),
            Self::Delete { key } => key.len(),
        }
    }
}

/// The documents are there, but the index cannot take them in: a bug of the index and no damage.
#[derive(Debug, thiserror::Error)]
#[error("the stored documents cannot be indexed: {0}")]
pub struct Unindexable(String);

type Job = Box<dyn FnOnce(&mut Durable) + Send>;

/// The store of one index generation. Calls take effect in the order they were made. A store
/// that cannot be written ends the process, as a failed commit does in the reference: going
/// on would leave an index that a restart cannot restore.
#[derive(Clone)]
pub struct Store {
    jobs: mpsc::Sender<Job>,
    room: Arc<Semaphore>,
}

impl Store {
    /// Opens or creates the store. Gives the saved index on top of `empty`, or else passes the
    /// committed documents, in order, to `load`, which is dropped before this returns. Fails for a
    /// file that is not a whole store of `identity`; a crash while a store is created leaves such
    /// a file.
    pub async fn open(
        path: &Path,
        identity: String,
        empty: Engine,
        load: impl FnMut(Vec<Document>) + Send + 'static,
    ) -> Result<(Self, Option<Engine>)> {
        let (path, (opened, result)) = (path.to_owned(), oneshot::channel());
        let store = Self::start(move || {
            // Reading a damaged file can panic.
            let read = panics::attempt(super::MANAGER, || Durable::open(&path, identity, empty, load));
            let (durable, outcome) = match read.unwrap_or_else(|panic| Err(anyhow::anyhow!("the file is damaged: {panic}"))) {
                Ok((durable, restored)) => (Some(durable), Ok(restored)),
                Err(e) => (None, Err(e)),
            };
            // Nobody waits any more when the index was dropped meanwhile.
            opened.send(outcome).ok();
            durable
        })?;
        let restored = result.await??;
        Ok((store, restored))
    }

    /// Starts the thread of the store that `open` gives. It ends when the last handle is dropped.
    fn start(open: impl FnOnce() -> Option<Durable> + Send + 'static) -> Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        std::thread::Builder::new().name("store".to_owned()).spawn(move || {
            if let Some(mut durable) = open() {
                panics::run("failed to write the index store", || queue.iter().for_each(|job| job(&mut durable)));
            }
        })?;
        Ok(Self { jobs, room: Arc::new(Semaphore::new(MAX_WAITING_BYTES)) })
    }

    /// The position of the last commit. The reference also resumes from there, not from
    /// what it indexed since.
    pub async fn committed_position(&self) -> Option<Position> {
        self.run("failed to read the index store", |durable| Ok(durable.committed.clone())).await.ok().flatten()
    }

    /// Stores the changes and the position they lead to with the next commit, and `index`, the
    /// index with the changes, to save then. Waits only while too many earlier changes have not
    /// reached the store.
    pub async fn apply(&self, writes: Vec<Write>, position: Position, index: Option<Engine>) {
        let bytes = writes.iter().map(Write::bytes).sum::<usize>().min(MAX_WAITING_BYTES);
        let room = self.room.clone().acquire_many_owned(u32::try_from(bytes).unwrap_or(u32::MAX)).await;
        drop(self.run("failed to write the index store", move |durable| {
            durable.apply(&writes)?;
            durable.position = Some(position);
            if index.is_some() {
                durable.index = index;
            }
            drop(room);
            Ok(())
        }));
    }

    /// Makes everything applied so far, and the position it led to, survive a restart. The
    /// commit happens whether or not the result is awaited; `failure` is the reason the
    /// process ends with when it fails.
    pub fn commit(&self, failure: &'static str) -> oneshot::Receiver<()> {
        self.run(failure, Durable::commit)
    }

    /// Forgets every document and commits `position` alone.
    pub async fn clear(&self, position: Option<Position>) {
        // The store thread answers every job or ends the process.
        self.run("failed to clear the index", |durable| durable.clear(position)).await.ok();
    }

    fn run<T: Send + 'static>(
        &self,
        failure: &'static str,
        job: impl FnOnce(&mut Durable) -> Result<T> + Send + 'static,
    ) -> oneshot::Receiver<T> {
        let (answer, answered) = oneshot::channel();
        let job: Job = Box::new(move |durable| match job(durable) {
            // Not every caller waits for the answer.
            Ok(done) => drop(answer.send(done)),
            Err(e) => crash(failure, format!("{e:#}")),
        });
        if self.jobs.send(job).is_err() {
            crash(failure, "the index store stopped");
        }
        answered
    }
}

struct Durable {
    identity: String,
    database: Database,
    uncommitted: Option<WriteTransaction>,
    /// The position that the next commit stores, and the one that the last commit stored.
    position: Option<Position>,
    committed: Option<Position>,
    next_number: u64,
    files: Files,
    /// The index as the next commit saves it, if it changed.
    index: Option<Engine>,
}

impl Durable {
    fn open(path: &Path, identity: String, empty: Engine, mut load: impl FnMut(Vec<Document>)) -> Result<(Self, Option<Engine>)> {
        let mut load = |documents| panics::attempt(super::MANAGER, || load(documents)).map_err(Unindexable);
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let database =
            Database::builder().set_cache_size(crate::memory::store_cache_bytes()).set_check_integrity_on_open(true).create(path)?;
        let transaction = database.begin_write()?;
        let stored = transaction.open_table(POSITION)?.get(())?.map(|stored| bson::deserialize_from_slice::<Stored>(stored.value()));
        let position = match stored.transpose()? {
            Some(stored) if stored.identity != identity => anyhow::bail!("the store is of another index or definition"),
            stored => stored.and_then(|stored| stored.position),
        };
        let mut files = Files::new(path.with_extension("segments"));
        let saved = transaction.open_table(SAVED)?.get(())?.map(|saved| Saved::decode(saved.value()));
        let restored = saved.map(|saved| restore(&mut files, saved, empty));
        let mut durable = Self {
            identity,
            database,
            uncommitted: None,
            position: position.clone(),
            committed: position,
            next_number: 0,
            files,
            index: None,
        };
        if let Some((engine, saved)) = restored.and_then(|restored| restored.map_err(|e| warn_unreadable(&e)).ok()) {
            // A crash can leave files that no commit names.
            durable.files.sweep(Some(&saved));
            durable.next_number = transaction.open_table(DOCUMENTS)?.last()?.map_or(0, |(number, _)| number.value() + 1);
            durable.uncommitted = Some(transaction);
            return Ok((durable, Some(engine)));
        }
        durable.files = Files::new(path.with_extension("segments"));
        durable.files.sweep(None);
        let mut documents = Vec::new();
        let mut next_number = 0;
        for row in transaction.open_table(DOCUMENTS)?.iter()? {
            let (number, document) = row?;
            next_number = number.value() + 1;
            // Not with serde, which reads `{"$numberLong": "5"}` as a number (`bsonx::FromRaw`).
            documents.push(Document::from_reader(document.value())?);
            if documents.len() == LOADED_DOCUMENTS {
                load(std::mem::take(&mut documents))?;
            }
        }
        load(documents)?;
        (durable.next_number, durable.uncommitted) = (next_number, Some(transaction));
        Ok((durable, None))
    }

    fn apply(&mut self, writes: &[Write]) -> Result<()> {
        let mut next_number = self.next_number;
        let transaction = self.transaction()?;
        let (mut documents, mut numbers) = (transaction.open_table(DOCUMENTS)?, transaction.open_table(NUMBERS)?);
        for write in writes {
            let replaced = match write {
                Write::Upsert { key, document } => {
                    documents.insert(next_number, document.as_slice())?;
                    let replaced = numbers.insert(key.as_slice(), next_number)?;
                    next_number += 1;
                    replaced
                }
                Write::Delete { key } => numbers.remove(key.as_slice())?,
            };
            if let Some(number) = replaced {
                documents.remove(number.value())?;
            }
        }
        drop((documents, numbers));
        self.next_number = next_number;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        let started = Instant::now();
        let position = bson::serialize_to_vec(&Stored { identity: self.identity.clone(), position: self.position.clone() })?;
        self.transaction()?.open_table(POSITION)?.insert((), position.as_slice())?;
        let saved = self.index.take().map(|index| self.files.save(&index)).transpose()?;
        if let Some(saved) = &saved {
            self.transaction()?.open_table(SAVED)?.insert((), saved.encode()?.as_slice())?;
        }
        if let Some(transaction) = self.uncommitted.take() {
            transaction.commit()?;
        }
        self.committed.clone_from(&self.position);
        if let Some(saved) = &saved {
            self.files.sweep(Some(saved));
        }
        INDEXES.commits.since(started);
        Ok(())
    }

    fn clear(&mut self, position: Option<Position>) -> Result<()> {
        self.transaction()?.delete_table(DOCUMENTS)?;
        self.transaction()?.delete_table(NUMBERS)?;
        self.transaction()?.delete_table(SAVED)?;
        (self.position, self.index) = (position, None);
        self.commit()?;
        self.files.sweep(None);
        Ok(())
    }

    fn transaction(&mut self) -> Result<&WriteTransaction> {
        Ok(match &mut self.uncommitted {
            Some(transaction) => transaction,
            none => none.insert(self.database.begin_write()?),
        })
    }
}

/// The index that `saved` describes, read from its files, and `saved`.
fn restore(files: &mut Files, saved: Result<Saved>, empty: Engine) -> Result<(Engine, Saved)> {
    let started = Instant::now();
    let saved = saved?;
    let engine = files.restore(&saved, empty)?;
    let millis = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    crate::info!(super::MANAGER, "Opened the saved index", "segments" => saved.segments(), "durationMs" => millis);
    Ok((engine, saved))
}

fn warn_unreadable(e: &anyhow::Error) {
    crate::warn!(super::MANAGER, "The saved index cannot be read, indexing the stored documents again", "error" => format!("{e:#}"));
}

/// Waits until the thread of a dropped store has closed its file, as the end of a process does.
#[cfg(test)]
pub async fn until_closed(path: &Path) {
    let start = std::time::Instant::now();
    // Reading changes nothing in the file, whatever state it was left in.
    while matches!(redb::ReadOnlyDatabase::open(path), Err(redb::DatabaseError::DatabaseAlreadyOpen)) {
        assert!(start.elapsed().as_secs() < 60, "{} stays open", path.display());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[cfg(test)]
#[path = "durable_tests.rs"]
mod tests;
