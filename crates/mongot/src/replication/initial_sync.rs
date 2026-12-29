//! One initial sync attempt: scan windows over the collection, each followed by the change
//! stream events up to the end of that window (`BufferlessInitialSyncManager`).
//!
//! Nothing is lost between scan and stream: every scan reads a majority snapshot at or after
//! the high water mark, and the one change stream of the attempt delivers every write after it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bson::{Bson, Document, RawDocumentBuf, Timestamp, doc};
use rayon::prelude::*;

use super::durable::{Position, ScanPosition};
use super::mongod::{Batch, Cause, Cursor, Failure, IDL_FAILED_TO_PARSE, INITIAL_SYNC_ID_MISMATCH, UNSUPPORTED_VERSION};
use super::source::{Event, token_time};
use super::{Manager, Target};
use crate::live::Change;
use crate::log::crash;
use crate::metrics::replication::{Batches, Phase, SYNCS};

const SCAN_WINDOW: Duration = Duration::from_secs(300);
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_LAG_SECONDS: u32 = 60;
const EVENTS_IN_FIRST_BATCH: &str = "aggregation response cursor had events even though batchSize 0 was specified";

/// The progress of one attempt.
struct Attempt<'a, T> {
    manager: &'a mut Manager<T>,
    scan: ScanPosition,
    /// Every write up to this time is indexed, or will be by the rest of the scan.
    high_water_mark: Timestamp,
    stream_start: Timestamp,
    /// The change stream. It opens after the first scan window and stays open to the end.
    stream: Option<Cursor>,
    stream_token: Option<Document>,
}

impl<T: Target> Manager<T> {
    /// Runs one attempt and its first commit. Returns the change stream token that steady
    /// state continues after.
    pub(super) async fn sync(&mut self, resume: Option<(Timestamp, ScanPosition)>, natural: bool) -> Result<Document, Failure> {
        let fresh = resume.is_none();
        self.writes_start(Phase::InitialSync);
        crate::metrics::count("initialsync.dispatcher.syncSource", &[("hostName", &self.member.host)]);
        let (high_water_mark, scan) = match resume {
            Some(position) => position,
            None if natural => (self.member.sync.majority_optime().await?, ScanPosition::Natural(doc! {})),
            None => (self.member.sync.majority_optime().await?, ScanPosition::Id(Bson::MinKey)),
        };
        if natural {
            self.member.sync.fsync().await?;
        }
        // A fresh sync's first scan reads a snapshot that holds the events at the high water
        // mark. A resumed sync reads them again: the events of one transaction share an optime.
        let stream_start = Timestamp { time: high_water_mark.time, increment: high_water_mark.increment + u32::from(fresh) };
        let mut attempt = Attempt { manager: self, scan, high_water_mark, stream_start, stream: None, stream_token: None };
        let synced = attempt.run().await;
        let token = attempt.stream_token.take();
        drop(attempt);
        synced?;
        let token = token.ok_or_else(Failure::malformed_reply)?;
        self.target.commit(Position::Steady(self.source.collection.clone(), token.clone())).await?;
        Ok(token)
    }
}

impl<T: Target> Attempt<'_, T> {
    async fn run(&mut self) -> Result<(), Failure> {
        loop {
            let started = Instant::now();
            let unfinished = self.scan_window().await?;
            SYNCS.scans.since(started);
            let started = Instant::now();
            let scan_end = self.manager.member.sync.majority_optime().await?;
            self.apply_next_events().await?;
            while scan_end > self.high_water_mark {
                self.apply_next_events().await?;
            }
            if !unfinished {
                SYNCS.catch_ups.since(started);
                return Ok(());
            }
            let deadline = Instant::now() + CATCH_UP_TIMEOUT;
            while Instant::now() < deadline && self.lag_seconds().await? > MAX_LAG_SECONDS {
                self.apply_next_events().await?;
            }
            SYNCS.catch_ups.since(started);
        }
    }

    async fn lag_seconds(&self) -> Result<u32, Failure> {
        let now = self.manager.member.sync.majority_optime().await?;
        Ok(now.time.saturating_sub(self.high_water_mark.time))
    }

    /// Scans for at most one window. Returns whether the collection has more to scan.
    async fn scan_window(&mut self) -> Result<bool, Failure> {
        let manager = &mut *self.manager;
        manager.check_collection_name().await?;
        let natural = matches!(self.scan, ScanPosition::Natural(_));
        if natural && !supports_natural_order(manager.member.sync.version().await.as_deref()) {
            return Err(Failure::Resync(Cause::own(UNSUPPORTED_VERSION, "unsupported mongodb version")));
        }
        let command = manager.source.scan(&self.scan, self.high_water_mark);
        let started = Instant::now();
        let (cursor, first) = manager.member.sync.open(&manager.source.database, command).await?;
        SYNCS.opened_scans.since(started);
        manager.target.scan_opened(&manager.member.sync, self.high_water_mark);
        let unfinished = self.read_scan(cursor, first).await?;
        if !unfinished {
            self.manager.target.scan_finished(&self.scan).await?;
        }
        Ok(unfinished)
    }

    /// Indexes the batches of a scan cursor until it ends or the window is over, and returns
    /// whether the cursor had more. While one batch is indexed the next one is fetched.
    async fn read_scan(&mut self, mut cursor: Cursor, first: Batch<RawDocumentBuf>) -> Result<bool, Failure> {
        let deadline = Instant::now() + SCAN_WINDOW;
        if !cursor.is_open() {
            // An empty result can also mean the collection was dropped or renamed.
            self.manager.check_collection_name().await?;
        }
        let mut batch = first;
        let mut previous = match &self.scan {
            ScanPosition::Natural(token) if !token.is_empty() => Some(token.clone()),
            ScanPosition::Natural(_) | ScanPosition::Id(_) => None,
        };
        loop {
            if matches!(self.scan, ScanPosition::Natural(_)) {
                check_scan_token(batch.token.as_ref(), previous.as_ref())?;
                previous.clone_from(&batch.token);
            }
            if !cursor.is_open() || Instant::now() >= deadline {
                if !cursor.is_open() {
                    self.manager.target.scan_exhausted();
                }
                self.index_scanned(batch).await?;
                return Ok(cursor.is_open());
            }
            let of_type = self.manager.meters.scan.clone();
            // While memory is short the next batch waits for this one, so only one is in memory.
            if crate::memory::is_short() {
                self.index_scanned(batch).await?;
                let (fetched_from, next) = more(cursor, of_type).await;
                cursor = fetched_from;
                batch = self.fetched(next).await?;
                continue;
            }
            let fetching = tokio::spawn(more(cursor, of_type));
            let indexed = self.index_scanned(batch).await;
            let (fetched_from, next) = fetching.await.map_err(|e| Failure::Unexpected(e.to_string()))?;
            indexed?;
            cursor = fetched_from;
            batch = self.fetched(next).await?;
        }
    }

    /// The batch that a scan cursor fetched, or why it could not.
    async fn fetched(&mut self, next: Result<Batch<RawDocumentBuf>, Failure>) -> Result<Batch<RawDocumentBuf>, Failure> {
        match next {
            Ok(batch) => Ok(batch),
            Err(failure) => {
                // A drop or rename explains the failure better than its error code.
                self.manager.check_collection_name().await?;
                Err(failure)
            }
        }
    }

    async fn index_scanned(&mut self, batch: Batch<RawDocumentBuf>) -> Result<(), Failure> {
        let scanned = decode(&batch.documents)?.into_iter();
        let changes: Vec<Change> = scanned.map(|d| self.manager.source.scanned(d)).collect();
        let Some(Change::Upsert(last)) = changes.last() else {
            return Ok(());
        };
        let end_of_scan = |token: &Document| token.get("$recordId") == Some(&Bson::Null);
        match (&mut self.scan, batch.token) {
            // The token at the end of the scan has no record id and cannot be resumed from.
            (ScanPosition::Natural(token), Some(next)) if !end_of_scan(&next) => *token = next,
            (ScanPosition::Natural(_), _) => {}
            (ScanPosition::Id(id), _) => *id = last.get("_id").cloned().unwrap_or(Bson::Null),
        }
        let documents = changes.len();
        let position = self.position();
        let bytes = self.manager.apply(changes, position).await?;
        let meters = &self.manager.meters;
        meters.synced(&meters.scan, documents, bytes);
        Ok(())
    }

    /// Reads and applies one change stream batch, opening the stream at the first call.
    async fn apply_next_events(&mut self) -> Result<(), Failure> {
        let manager = &mut *self.manager;
        let batch = match &mut self.stream {
            Some(stream) => {
                let started = Instant::now();
                let batch = stream.more::<Event>().await?;
                SYNCS.event_batches.since(started);
                manager.meters.catch_up.fetched(started);
                batch.documents.iter().for_each(|event| manager.meters.event(event.size));
                batch
            }
            None => {
                manager.check_collection_name().await?;
                let command = manager.source.change_stream(self.stream_start);
                let (stream, first) = manager.member.sync.open(&manager.source.database, command).await?;
                self.stream = Some(stream);
                if !first.documents.is_empty() {
                    return Err(Failure::Unexpected(EVENTS_IN_FIRST_BATCH.to_owned()));
                }
                first
            }
        };
        let token = batch.token.ok_or_else(Failure::malformed_reply)?;
        self.high_water_mark = token_time(&token).unwrap_or_else(|| crash("failed to parse optime out of resume token", &token));
        self.stream_token = Some(token);
        // An event about the collection ends the attempt; its failure says how.
        let (changed, lifecycle): (Vec<Event>, Vec<Event>) = batch.documents.into_iter().partition(Event::is_document_change);
        if let Some(event) = lifecycle.into_iter().next() {
            manager.source.change(event, false)?;
        }
        let changes = manager.changes(changed, Phase::InitialSync).await?;
        let documents = changes.len();
        SYNCS.events.add(documents.try_into().unwrap_or(u64::MAX));
        let position = self.position();
        let bytes = self.manager.apply(changes, position).await?;
        let meters = &self.manager.meters;
        meters.synced(&meters.catch_up, documents, bytes);
        Ok(())
    }

    fn position(&self) -> Position {
        Position::InitialSync(self.high_water_mark, self.scan.clone())
    }
}

/// The next batch of a scan cursor, timed for the meters.
async fn more(mut cursor: Cursor, of_type: Arc<Batches>) -> (Cursor, Result<Batch<RawDocumentBuf>, Failure>) {
    let started = Instant::now();
    let next = cursor.more().await;
    SYNCS.scan_batches.since(started);
    of_type.fetched(started);
    (cursor, next)
}

/// Reads the documents of a scan batch on the indexing threads. Read on the thread that fetches,
/// they made the next fetch wait as long as indexing the batch did.
fn decode(documents: &[RawDocumentBuf]) -> Result<Vec<Document>, Failure> {
    let read = || documents.par_iter().map(|raw| Document::try_from(raw.as_ref())).collect::<Result<Vec<_>, _>>();
    tokio::task::block_in_place(|| crate::engine::load::indexing(read)).map_err(|_| Failure::malformed_reply())
}

/// The version gate of `AggregateCommandCollectionScanMongoClient`: resumable natural-order
/// scans work from 8.0.14, 8.2.1 and 8.3 on.
fn supports_natural_order(version: Option<&[i32]>) -> bool {
    match version {
        Some([major, ..]) if *major != 8 => *major > 8,
        Some([8, 0, patch, ..]) => *patch >= 14,
        Some([8, 2, patch, ..]) => *patch >= 1,
        Some([8, minor, ..]) => *minor >= 3,
        _ => false,
    }
}

/// Checks the resume token of a natural-order batch against the token before it. Record ids
/// are only valid for one incarnation of a node's data, which `$initialSyncId` names.
fn check_scan_token(token: Option<&Document>, previous: Option<&Document>) -> Result<(), Failure> {
    let invalid = |code, name: &str, message| Err(Failure::Resync(Cause { code, name: name.to_owned(), message }));
    let missing = |field| invalid(IDL_FAILED_TO_PARSE, "IDLFailedToParse", format!("Missing field {field}"));
    let Some(token) = token else {
        return missing("postBatchResumeToken");
    };
    let Some(previous) = previous else {
        return Ok(());
    };
    match token.get("$initialSyncId") {
        Some(id @ Bson::Binary(_)) if Some(id) == previous.get("$initialSyncId") => Ok(()),
        Some(Bson::Binary(_)) => invalid(INITIAL_SYNC_ID_MISMATCH, "InitialSyncIdMismatch", String::new()),
        _ => missing("initialSyncId"),
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(&[7, 0, 30, 0], false)]
    #[case(&[8, 0, 13, 0], false)]
    #[case(&[8, 0, 14, 0], true)]
    #[case(&[8, 1, 9, 0], false)]
    #[case(&[8, 2, 0, 0], false)]
    #[case(&[8, 2, 1, 0], true)]
    #[case(&[8, 3, 0, 0], true)]
    #[case(&[9, 0, 0, 0], true)]
    fn gates_natural_order_on_the_server_version(#[case] version: &[i32], #[case] allowed: bool) {
        assert_eq!(supports_natural_order(Some(version)), allowed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scan_batch_is_read_in_order() {
        let raws: Vec<RawDocumentBuf> = (0..100).map(|i| RawDocumentBuf::try_from(&doc! {"_id": i}).unwrap()).collect();
        let read = decode(&raws).unwrap();
        assert_eq!(read, (0..100).map(|i| doc! {"_id": i}).collect::<Vec<_>>());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_document_that_is_not_bson_is_a_malformed_reply() {
        let element_of_unknown_type = RawDocumentBuf::from_bytes(vec![8, 0, 0, 0, 0x20, b'a', 0, 0]).unwrap();
        assert!(
            matches!(decode(&[element_of_unknown_type]), Err(failure) if failure.to_string() == Failure::malformed_reply().to_string())
        );
    }

    #[test]
    fn an_unknown_version_does_not_support_natural_order() {
        assert!(!supports_natural_order(None));
    }

    fn sync_id(byte: u8) -> Bson {
        Bson::Binary(bson::Binary { subtype: bson::spec::BinarySubtype::Uuid, bytes: vec![byte; 16] })
    }

    #[rstest]
    #[case::no_token(None, None, Some(IDL_FAILED_TO_PARSE))]
    #[case::first_batch(Some(doc! {"$recordId": 1_i64}), None, None)]
    #[case::same_id(Some(doc! {"$initialSyncId": sync_id(1)}), Some(doc! {"$initialSyncId": sync_id(1)}), None)]
    #[case::changed_id(Some(doc! {"$initialSyncId": sync_id(2)}), Some(doc! {"$initialSyncId": sync_id(1)}), Some(INITIAL_SYNC_ID_MISMATCH))]
    #[case::no_id(Some(doc! {"$recordId": 1_i64}), Some(doc! {"$initialSyncId": sync_id(1)}), Some(IDL_FAILED_TO_PARSE))]
    fn checks_scan_tokens(#[case] token: Option<Document>, #[case] previous: Option<Document>, #[case] code: Option<i32>) {
        let failed = match check_scan_token(token.as_ref(), previous.as_ref()) {
            Ok(()) => None,
            Err(Failure::Resync(cause)) => Some(cause.code),
            Err(other) => panic!("unexpected failure {other}"),
        };
        assert_eq!(failed, code);
    }
}
