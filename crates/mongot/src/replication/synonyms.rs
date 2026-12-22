//! Synonym collection sync (`SynonymMappingManager`): every synonym mapping of an index is
//! rebuilt by a full scan of its source collection, at start and whenever a poll of the
//! collection's change stream sees an event. Mappings keep no durable state.

use std::sync::PoisonError;
use std::time::{Duration, Instant};

use bson::{Document, doc};
use futures::future::join_all;
use tokio::sync::{AcquireError, OwnedSemaphorePermit};

use super::limits::Slots;
use super::mongod::{Cursor, Failure, Mongod, RETRYABLE_CODES};
use crate::analysis::Analyzer;
use crate::engine::{SynonymMapping, SynonymSource, Synonyms};
use crate::live::LiveIndex;
use crate::metrics::synonyms::SYNONYMS;
use crate::model::{Detail, SynonymStatus};
use crate::panics;

const LOGGER: &str = "com.xgen.mongot.replication.mongodb.synonyms.SynonymSyncException";
const POLL_PERIOD: Duration = Duration::from_secs(10);
const BACKOFF: Duration = Duration::from_secs(30);
const NAMESPACE_NOT_FOUND: i32 = 26;
/// The codes that `SynonymSyncException` knows as transient, besides the retryable ones.
const TRANSIENT_CODES: [i32; 6] = [43, 70, 136, 175, 280, 286];

/// One mapping's source collection.
struct Mapping<'a> {
    mongod: &'a Mongod,
    slots: &'a Slots,
    index: &'a LiveIndex,
    name: String,
    collection: String,
    analyzer: Analyzer,
}

/// Keeps the synonym mappings of `index` in step with their collections until aborted. Every scan
/// and every poll takes one of the `slots`.
pub async fn sync(mongod: &Mongod, slots: &Slots, index: &LiveIndex) {
    let mappings: Vec<Mapping> = {
        let engine = index.engine.read().unwrap_or_else(PoisonError::into_inner);
        let sources = engine.synonym_sources().iter();
        let mapping = |source: &SynonymSource| {
            let (name, collection) = (source.name.clone(), source.source.get("collection")?.clone());
            Some(Mapping { mongod, slots, index, name, collection, analyzer: source.analyzer.clone() })
        };
        sources.filter_map(mapping).collect()
    };
    join_all(mappings.into_iter().map(Mapping::sync)).await;
}

/// The change stream of the last poll, with the point it was opened at. It stays open, also
/// through a rescan, until a poll resumes from elsewhere (`ResettableChangeStreamClient`).
#[derive(Default)]
struct Stream(Option<(Cursor, Document)>);

impl Mapping<'_> {
    async fn sync(self) {
        if let Err(panic) = panics::caught(LOGGER, self.replicate()).await {
            crate::error!(LOGGER, "Failing due to unexpected error.", "mapping" => &self.name, "error" => &panic);
            self.set(SynonymStatus::Failed, Some(panic), None);
        }
    }

    async fn replicate(&self) {
        self.set(SynonymStatus::InitialSync, None, None);
        let mut is_first = true;
        let mut stream = Stream::default();
        loop {
            if !std::mem::take(&mut is_first) {
                SYNONYMS.rescans.inc();
            }
            let mut resume = match self.scan().await {
                Ok(scanned_at) => doc! {"startAtOperationTime": scanned_at},
                Err(failure) => {
                    self.failed(failure).await;
                    continue;
                }
            };
            // Any event means a rescan: a mapping is always built from the whole collection.
            loop {
                tokio::time::sleep(POLL_PERIOD).await;
                stream.reset(&resume).await;
                match self.poll(&mut stream, &resume).await {
                    Ok(Some(unchanged_up_to)) => resume = doc! {"startAfter": unchanged_up_to},
                    Ok(None) => break,
                    Err(failure) => {
                        self.failed(failure).await;
                        break;
                    }
                }
            }
        }
    }

    /// Reads the whole collection into the mapping and returns the time the scan read at.
    async fn scan(&self) -> Result<bson::Timestamp, Failure> {
        let _slot = self.take_slot().await;
        let started = Instant::now();
        SYNONYMS.scans.inc();
        let command = doc! {"find": &self.collection, "noCursorTimeout": true, "readConcern": {"level": "majority"}};
        let (mut cursor, first) = self.mongod.open::<Document>(self.index.entry.database(), command).await?;
        SYNONYMS.opened_scans.since(started);
        let mut documents = first.documents;
        while cursor.is_open() {
            let fetched = Instant::now();
            documents.extend(cursor.more().await?.documents);
            SYNONYMS.scan_batches.since(fetched);
        }
        self.load(&documents);
        SYNONYMS.scan_times.since(started);
        SYNONYMS.syncs.since(started);
        Ok(cursor.operation_time)
    }

    /// Waits for a turn, counted as queued until it comes.
    async fn take_slot(&self) -> Result<OwnedSemaphorePermit, AcquireError> {
        let _queued = SYNONYMS.waiting.hold();
        self.slots.take().await
    }

    /// Looks for a change since `resume`, in the stream that was opened there or a new one.
    /// Returns the token up to which nothing changed.
    async fn poll(&self, stream: &mut Stream, resume: &Document) -> Result<Option<Document>, Failure> {
        let _slot = self.take_slot().await;
        let started = Instant::now();
        let batch = match &mut stream.0 {
            Some((cursor, _)) => {
                let batch = cursor.more::<Document>().await?;
                SYNONYMS.event_batches.since(started);
                batch
            }
            None => {
                let command = doc! {"aggregate": &self.collection, "pipeline": [{"$changeStream": resume}], "cursor": {"batchSize": 1.0}};
                let (cursor, first) = self.mongod.open(self.index.entry.database(), command).await?;
                stream.0 = Some((cursor, resume.clone()));
                first
            }
        };
        SYNONYMS.syncs.since(started);
        Ok(batch.token.filter(|_| batch.documents.is_empty()))
    }

    /// `SynonymSyncException`: a missing collection is an empty mapping, everything else is
    /// retried after a backoff with the mapping as it is.
    async fn failed(&self, failure: Failure) {
        SYNONYMS.failures.inc();
        let (Failure::Transient(cause) | Failure::Resync(cause)) = failure else {
            return tokio::time::sleep(BACKOFF).await;
        };
        let code = cause.code;
        if code == NAMESPACE_NOT_FOUND {
            crate::info!(LOGGER, "synonym mapping completed exceptionally with DROPPED type exception");
            return self.load(&[]);
        }
        if code > 0 && !RETRYABLE_CODES.contains(&code) && !TRANSIENT_CODES.contains(&code) {
            crate::warn!(LOGGER, "unknown exception from mongo client", "code" => code);
        }
        tokio::time::sleep(BACKOFF).await;
    }

    /// Builds the mapping of the documents, or notes why one of them makes it invalid.
    fn load(&self, documents: &[Document]) {
        match SynonymMapping::new(self.analyzer.clone(), documents) {
            Ok(mapping) => self.set(SynonymStatus::Ready, None, Some(mapping)),
            Err(problem) => self.set(SynonymStatus::Invalid, Some(problem), None),
        }
    }

    fn set(&self, status: SynonymStatus, problem: Option<String>, mapping: Option<SynonymMapping>) {
        let synonyms = Synonyms { status: Detail::new(status, problem), mapping };
        let mut engine = self.index.engine.write().unwrap_or_else(PoisonError::into_inner);
        engine.synonyms.insert(self.name.clone(), synonyms);
    }
}

impl Stream {
    /// Kills the cursor unless it was opened at `resume`, before the poll waits for its turn and
    /// opens another (`ResettableChangeStreamClient.reset`).
    async fn reset(&mut self, resume: &Document) {
        if let Some((cursor, _)) = self.0.take_if(|(_, opened_at)| opened_at != resume) {
            cursor.kill().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::fake_mongod::{self, cursor};

    #[derive(Default)]
    struct Recorded(Mutex<Vec<String>>);

    impl fake_mongod::Answer for Recorded {
        async fn answer(&self, command: Document, address: SocketAddr) -> Document {
            let name = command.keys().next().cloned().unwrap_or_default();
            self.0.lock().unwrap().push(name.clone());
            match name.as_str() {
                "aggregate" => cursor(7, vec![]),
                "killCursors" => doc! {"ok": 1.0},
                _ => fake_mongod::hello(address),
            }
        }
    }

    #[rstest::rstest]
    #[case::from_elsewhere(doc! {"startAfter": {"_data": "82"}}, true)]
    #[case::from_where_it_was_opened(doc! {"startAtOperationTime": bson::Timestamp { time: 1, increment: 1 }}, false)]
    #[tokio::test]
    async fn a_reset_kills_the_stream_before_it_returns_unless_it_resumes_where_the_stream_was_opened(
        #[case] resume: Document,
        #[case] killed: bool,
    ) {
        let recorded = Arc::new(Recorded::default());
        let mongod = Mongod::new(fake_mongod::client(fake_mongod::start(recorded.clone()).await, 1));
        let opened_at = doc! {"startAtOperationTime": bson::Timestamp { time: 1, increment: 1 }};
        let (cursor, _) = mongod.open::<Document>("test", doc! {"aggregate": "s", "pipeline": [], "cursor": {}}).await.unwrap();
        let mut stream = Stream(Some((cursor, opened_at)));
        stream.reset(&resume).await;
        let kills = recorded.0.lock().unwrap().iter().filter(|name| *name == "killCursors").count();
        assert_eq!((kills, stream.0.is_none()), (usize::from(killed), killed));
    }
}
