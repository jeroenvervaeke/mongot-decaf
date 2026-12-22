//! The durable state of one index: the saved index and how far replication got.
//!
//! A commit saves the index in files next to a redb file, and names them in the same transaction
//! as the position, so after a restart the segments and the position always belong together, as
//! a Lucene index and its commit user data do in the reference. Like the reference, the store
//! keeps no copy of the source documents: an index whose files cannot be read is built again
//! from mongod (`IndexDirectoryHelper.attemptToRecoverUnreadableIndex`).
//!
//! Committing happens on a thread of its own: a commit waits for the disk, up to seconds after a
//! large initial sync, and replication goes on in the meantime.

use std::path::Path;
use std::sync::mpsc;
use std::time::Instant;

use anyhow::Result;
use bson::{Bson, Document, Timestamp};
use redb::{Database, ReadableTable, TableDefinition, TableHandle, WriteTransaction};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

use crate::engine::vector::Disk;
use crate::engine::{Engine, Files, Saved};
use crate::log::crash;
use crate::metrics::index::INDEXES;
use crate::panics;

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

type Job = Box<dyn FnOnce(&mut Durable) + Send>;

/// The store of one index generation. Calls take effect in the order they were made. A store
/// that cannot be written ends the process, as a failed commit does in the reference: going
/// on would leave an index that a restart cannot restore.
#[derive(Clone)]
pub struct Store {
    jobs: mpsc::Sender<Job>,
    closed: watch::Receiver<()>,
}

impl Store {
    /// Opens or creates the store. Gives the saved index on top of `empty`, or `None` for a new
    /// store. Fails for a file that is not a whole store of `identity`, which a crash while a
    /// store is created leaves, and for a store whose saved index is missing or cannot be read.
    pub async fn open(path: &Path, identity: String, empty: Engine) -> Result<(Self, Option<Engine>)> {
        let (path, (opened, result)) = (path.to_owned(), oneshot::channel());
        let store = Self::start(move || {
            // Reading a damaged file can panic.
            let read = panics::attempt(super::MANAGER, || Durable::open(&path, identity, empty));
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
        let (closing, closed) = watch::channel(());
        std::thread::Builder::new().name("store".to_owned()).spawn(move || {
            let _closing = closing;
            if let Some(mut durable) = open() {
                panics::run("failed to write the index store", || queue.iter().for_each(|job| job(&mut durable)));
            }
        })?;
        Ok(Self { jobs, closed })
    }

    /// The position of the last commit. The reference also resumes from there, not from
    /// what it indexed since.
    pub async fn committed_position(&self) -> Option<Position> {
        self.run("failed to read the index store", |durable| Ok(durable.committed.clone())).await.ok().flatten()
    }

    /// Stores the position with the next commit, and `index`, the index that leads to it, to
    /// save then.
    pub fn apply(&self, position: Position, index: Option<Engine>) {
        drop(self.run("failed to write the index store", move |durable| {
            durable.position = Some(position);
            if index.is_some() {
                durable.index = index;
            }
            Ok(())
        }));
    }

    /// Makes everything applied so far, and the position it led to, survive a restart. The
    /// commit happens whether or not the result is awaited; `failure` is the reason the
    /// process ends with when it fails.
    pub fn commit(&self, failure: &'static str) -> oneshot::Receiver<()> {
        self.run(failure, Durable::commit)
    }

    /// Calls `on_saved` with where the vectors are in files after each commit that saves the
    /// index, so that the live index reads them from there and not from memory.
    pub fn on_saved(&self, on_saved: impl Fn(&Disk) + Send + 'static) {
        drop(self.run("failed to write the index store", move |durable| {
            durable.on_saved = Some(Box::new(on_saved));
            Ok(())
        }));
    }

    /// Changes for the last time when the store has done every job it was given and closed its
    /// file, which happens once every handle is dropped.
    pub fn closed(&self) -> watch::Receiver<()> {
        self.closed.clone()
    }

    /// Forgets the index and commits `position` with an empty one.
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
    files: Files,
    /// The index as the next commit saves it, if it changed.
    index: Option<Engine>,
    /// The index without documents, which `clear` saves.
    empty: Engine,
    /// Told where the vectors are in files after each commit that saved the index.
    on_saved: Option<OnSaved>,
}

type OnSaved = Box<dyn Fn(&Disk) + Send>;

impl Durable {
    fn open(path: &Path, identity: String, empty: Engine) -> Result<(Self, Option<Engine>)> {
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let database =
            Database::builder().set_cache_size(crate::memory::store_cache_bytes()).set_check_integrity_on_open(true).create(path)?;
        let transaction = database.begin_write()?;
        // An older layout also kept every source document, which would stay on disk unused.
        if transaction.list_tables()?.any(|table| ![POSITION.name(), SAVED.name()].contains(&table.name())) {
            anyhow::bail!("the store is of an older layout");
        }
        let stored = transaction.open_table(POSITION)?.get(())?.map(|stored| bson::deserialize_from_slice::<Stored>(stored.value()));
        let stored = match stored.transpose()? {
            Some(stored) if stored.identity != identity => anyhow::bail!("the store is of another index or definition"),
            stored => stored,
        };
        let mut files = Files::new(path.with_extension("segments"));
        let saved = transaction.open_table(SAVED)?.get(())?.map(|saved| Saved::decode(saved.value()));
        let restored = match (saved, &stored) {
            (Some(saved), _) => Some(restore(&mut files, saved, empty.snapshot())?),
            (None, None) => None,
            (None, Some(_)) => anyhow::bail!("the store names no saved index"),
        };
        let position = stored.and_then(|stored| stored.position);
        // A crash can leave files that no commit names.
        files.sweep(restored.as_ref().map(|(_, saved)| saved));
        let durable = Self {
            identity,
            database,
            uncommitted: Some(transaction),
            position: position.clone(),
            committed: position,
            files,
            // The first commit of a new store saves an index, so that every position has one.
            index: restored.is_none().then(|| empty.snapshot()),
            empty,
            on_saved: None,
        };
        Ok((durable, restored.map(|(engine, _)| engine)))
    }

    fn commit(&mut self) -> Result<()> {
        let started = Instant::now();
        let position = bson::serialize_to_vec(&Stored { identity: self.identity.clone(), position: self.position.clone() })?;
        self.transaction()?.open_table(POSITION)?.insert((), position.as_slice())?;
        let saved = self.index.take().filter(|_| !self.files.is_damaged(None)).map(|index| self.files.save(&index)).transpose();
        if self.files.is_damaged(saved.as_ref().err()) {
            return self.forget_damaged();
        }
        let saved = saved?;
        if let Some(saved) = &saved {
            self.transaction()?.open_table(SAVED)?.insert((), saved.encode()?.as_slice())?;
        }
        if let Some(transaction) = self.uncommitted.take() {
            transaction.commit()?;
        }
        self.committed.clone_from(&self.position);
        if let Some(saved) = &saved {
            self.files.sweep(Some(saved));
            self.on_saved.iter().for_each(|on_saved| on_saved(&self.files.disk()));
        }
        INDEXES.commits.since(started);
        Ok(())
    }

    /// Commits the position without the saved index, whose files are damaged, and fails, which
    /// ends the process: after the restart the index is built again from mongod, as for a saved
    /// index that cannot be read. Going on would serve rows without values and fail every later
    /// save.
    fn forget_damaged(&mut self) -> Result<()> {
        self.transaction()?.delete_table(SAVED)?;
        if let Some(transaction) = self.uncommitted.take() {
            transaction.commit()?;
        }
        self.committed.clone_from(&self.position);
        self.files.sweep(None);
        anyhow::bail!("the saved index is damaged, the index is built again after the restart")
    }

    fn clear(&mut self, position: Option<Position>) -> Result<()> {
        (self.position, self.index) = (position, Some(self.empty.snapshot()));
        self.commit()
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
