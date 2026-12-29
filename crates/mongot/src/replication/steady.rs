//! Steady state: follow the collection's change stream from a resume token
//! (`ChangeStreamIndexManager`).

use std::time::{Duration, Instant};

use bson::{Bson, Document, doc};
use serde::Deserialize;
use tokio::sync::OwnedSemaphorePermit;
use tokio::task::JoinSet;

use super::durable::Position;
use super::limits::Slots;
use super::mongod::{Batch, Cause, Cursor, Failure, STREAM_EVENT};
use super::source::{Event, token_time};
use super::{Manager, Target};
use crate::bsonx::FromRaw;
use crate::live::Change;
use crate::metrics::replication::{self, Fetches, Phase};

const MODE_SELECTION_PERIOD: Duration = Duration::from_secs(60);
/// A smaller collection is not sampled: its averages say too little.
const SAMPLED_COLLECTION_DOCUMENTS: f64 = 10_000.0;
/// How much smaller projected documents must be before the projection pays off.
const PROJECTION_RATIO: f64 = 8.0;
const PARALLEL_READERS: i32 = 3;
/// A reader this far ahead of the slowest one waits for it.
const MAX_READER_GAP_SECONDS: u32 = 60;
const THROTTLED_RETRIES: u32 = 5;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CollectionStats {
    count: f64,
    avg_obj_size: f64,
}

/// What a batch asks for besides its changes.
#[derive(Debug)]
enum Lifecycle {
    Continue,
    /// Open a new stream after the token, on the collection's new name if it was renamed.
    Reopen(Document, Option<String>),
    End(Failure),
}

/// One of the cursors that share a change stream.
struct Reader {
    number: usize,
    cursor: Cursor,
    /// The fragments so far of an event that mongod split.
    fragments: Option<Document>,
    /// Every event of this reader up to this token is in `events` or was handed over before.
    reached: Document,
    /// The events that were fetched last.
    events: Vec<Event>,
    /// The limits that a fetch waits for: change streams, and those of auto-embedding indexes.
    slots: Vec<Slots>,
    /// Taken for a fetch, and kept until its events are applied: mongod is not asked for more
    /// than the indexes can take in.
    turns: Vec<OwnedSemaphorePermit>,
    fetches: Fetches,
}

/// Why a stream is opened again from the token it reached.
enum Reopened {
    /// The cursors are too old, or the projection mode changed.
    Renewed,
    /// Its collection was renamed or the stream was invalidated.
    Invalidated,
}

impl<T: Target> Manager<T> {
    /// Applies change stream events after `token` until the stream fails for good.
    pub(super) async fn follow(&mut self, mut token: Document) -> Failure {
        self.writes_start(Phase::SteadyState);
        let max_time = self.shared.settings.change_stream_max_time;
        let count = if super::flag("enableParallelChangeStreamReaders") { PARALLEL_READERS } else { 1 };
        let mut reopened = Reopened::Renewed;
        loop {
            // Several readers resume at the token's time, which every one of them has passed.
            // After an invalidate event that would read the event again.
            let start = match token_time(&token).filter(|_| count > 1 && matches!(reopened, Reopened::Renewed)) {
                Some(time) => doc! {"startAtOperationTime": time},
                None => doc! {"startAfter": &token},
            };
            let mut readers = Vec::new();
            for number in 0..count {
                let partition = (count > 1).then_some((number, count));
                let command = self.source.steady_stream(start.clone(), max_time, self.indexed_fields == Some(true), partition);
                let slots: Vec<Slots> =
                    [Some(self.shared.change_streams.clone()), self.embedding_get_mores.clone()].into_iter().flatten().collect();
                let _turn = self.shared.change_streams.take().await;
                match self.member.streams.open::<Document>(&self.source.database, command).await {
                    Ok((mut cursor, _)) => {
                        cursor.batch_size = self.shared.settings.get_more_batch_size;
                        let number = readers.len();
                        readers.push(Reader {
                            number,
                            cursor,
                            fragments: None,
                            reached: token.clone(),
                            events: Vec::new(),
                            slots,
                            turns: Vec::new(),
                            fetches: self.meters.fetches.clone(),
                        });
                    }
                    Err(failure) => return failure,
                }
            }
            reopened = match self.read_stream(readers, &mut token).await {
                Ok(reopened) => reopened,
                Err(failure) => {
                    replication::batch_failed(&failure);
                    return failure;
                }
            };
        }
    }

    /// Reads until the stream has to be opened again after `token`. The readers fetch at the
    /// same time, also while a batch is applied (`PartitionedChangeStreamClient`).
    async fn read_stream(&mut self, readers: Vec<Reader>, token: &mut Document) -> Result<Reopened, Failure> {
        // Jittered, so the cursors of many indexes do not reopen at the same time.
        let lifetime = self.shared.settings.change_stream_cursor_max_time.mul_f64(rand::random_range(0.9..1.1));
        let opened = Instant::now();
        let count = readers.len();
        let mut reached: Vec<Document> = readers.iter().map(|reader| reader.reached.clone()).collect();
        let mut waiting = readers;
        let mut finished: Vec<Reader> = Vec::new();
        // Dropping the set ends the fetches, and with them the cursors.
        let mut fetching = JoinSet::new();
        submit(&mut waiting, &mut fetching, slowest(&reached, &finished));
        loop {
            let Some(fetched) = fetching.join_next().await else {
                return Ok(Reopened::Renewed);
            };
            let mut reader = fetched.map_err(|e| Failure::Unexpected(e.to_string()))??;
            let _turns = std::mem::take(&mut reader.turns);
            let mut events = std::mem::take(&mut reader.events);
            if events.iter().all(Event::is_document_change) {
                if let Some(slot) = reached.get_mut(reader.number) {
                    slot.clone_from(&reader.reached);
                }
                waiting.push(reader);
            } else {
                // An event about the collection ends every reader. The changes before it are
                // applied once all readers are there, followed by the event itself.
                reader.events = events;
                finished.push(reader);
                if finished.len() < count {
                    submit(&mut waiting, &mut fetching, slowest(&reached, &finished));
                    continue;
                }
                events = gather(finished.iter_mut().map(|reader| std::mem::take(&mut reader.events)));
                reached = finished.iter().map(|reader| reader.reached.clone()).collect();
            }
            // The stream as a whole is read up to its slowest reader. Tokens order as text.
            let low_water_mark = reached.iter().min_by_key(|token| token.get_str("_data").unwrap_or_default());
            let low_water_mark = low_water_mark.unwrap_or(token).clone();
            let collection = self.source.collection.clone();
            let lifecycle = lifecycle(&events, &collection);
            // While this batch is applied the next one is fetched.
            submit(&mut waiting, &mut fetching, slowest(&reached, &finished));
            let changes = self.changes(events, Phase::SteadyState).await?;
            let documents = changes.len();
            let _turn = self.turn().await;
            self.meters.apply(documents, self.target.apply(changes, Position::Steady(collection, low_water_mark.clone()))).await?;
            match lifecycle {
                Lifecycle::Continue => *token = low_water_mark,
                Lifecycle::Reopen(after, new_name) => {
                    *token = after;
                    if let Some(new_name) = new_name {
                        self.source.collection = new_name;
                    }
                    return Ok(Reopened::Invalidated);
                }
                Lifecycle::End(failure) => return Err(failure),
            }
            if opened.elapsed() >= lifetime || self.selects_indexed_fields().await {
                return Ok(Reopened::Renewed);
            }
        }
    }

    /// Applies `changes` once it is the turn of this batch, and gives the bytes they took.
    pub(super) async fn apply(&mut self, changes: Vec<Change>, position: Position) -> Result<u64, Failure> {
        let _turn = self.turn().await;
        self.target.apply(changes, position).await
    }

    /// The turn of a batch to be applied, when the number of indexing threads is limited.
    async fn turn(&self) -> Option<OwnedSemaphorePermit> {
        self.shared.indexing.as_ref()?.take().await.ok()
    }

    /// The changes of a batch: the newest event that changes anything, per document
    /// (`ChangeStreamDocumentUtils.handleDocumentEvents`). They are decoded once it is the turn
    /// of this batch.
    pub(super) async fn changes(&self, events: Vec<Event>, phase: Phase) -> Result<Vec<Change>, Failure> {
        let _turn = self.shared.decoding.take().await;
        let started = Instant::now();
        let decoded = self.source.decode(events, phase)?;
        decoded.witnessed.iter().for_each(|applicable| replication::witnessed(phase, *applicable));
        decoded.to_delete.iter().for_each(|reason| self.meters.to_delete(*reason));
        if let Some(writes) = self.view_writes.as_ref().map(|writes| writes.of(phase)) {
            decoded.writes.iter().for_each(|write| writes.written(write, self.source.is_view()));
        }
        if phase == Phase::SteadyState {
            self.meters.decoded(started);
        }
        Ok(decoded.changes)
    }

    /// Decides once per index whether the stream should project the indexed fields
    /// (`HeuristicChangeStreamModeSelector`). True when the stream has to be reopened for it.
    async fn selects_indexed_fields(&mut self) -> bool {
        if self.indexed_fields.is_some() || self.mode_checked.elapsed() < MODE_SELECTION_PERIOD {
            return false;
        }
        self.mode_checked = Instant::now();
        let (Some(projection), Some(_)) = (&self.source.projection, self.source.stream_projection()) else {
            self.indexed_fields = Some(false);
            return false;
        };
        let database = &self.source.database;
        let stats = self.member.sync.run::<CollectionStats>(database, doc! {"collStats": &self.source.collection}, None).await;
        let Some(stats) = stats.ok().filter(|stats| stats.count >= SAMPLED_COLLECTION_DOCUMENTS) else {
            return false;
        };
        let Ok((_, sample)) = self.member.sync.open::<Document>(database, self.source.sample(projection)).await else {
            return false;
        };
        let sizes: Vec<usize> =
            sample.documents.iter().filter_map(|document| bson::serialize_to_vec(document).ok()).map(|bytes| bytes.len()).collect();
        let average = u32::try_from(sizes.iter().sum::<usize>() / sizes.len().max(1)).map_or(0.0, f64::from);
        self.indexed_fields = Some(average > 0.0 && stats.avg_obj_size / average > PROJECTION_RATIO);
        self.indexed_fields == Some(true)
    }
}

impl Reader {
    /// Fetches the next batch. A rename is only complete with the event after it, which can
    /// come in a later batch.
    async fn fetch(mut self) -> Result<Self, Failure> {
        let asked = Instant::now();
        for slots in &self.slots {
            self.turns.extend(slots.take().await.ok());
        }
        self.fetches.scheduled(asked);
        loop {
            let batch = self.fetches.record(next_batch(&mut self.cursor)).await?;
            let after_batch = batch.token.ok_or_else(|| Failure::Transient(Cause::own(0, "missing postBatchResumeToken")))?;
            for event in batch.documents {
                // A fragment is counted as mongod sent it; a whole event is counted once decoded.
                let is_fragment = event.contains_key("splitEvent");
                if is_fragment {
                    self.fetches.event(bson::serialize_to_vec(&event).map_or(0, |bytes| bytes.len()));
                }
                if let Some(whole) = assemble(&mut self.fragments, event) {
                    let whole = bson::RawDocumentBuf::try_from(&whole).map_err(|_| Failure::malformed_reply())?;
                    let event = Event::from_raw(&whole).map_err(|_| Failure::malformed_reply())?;
                    if !is_fragment {
                        self.fetches.event(event.size);
                    }
                    self.events.push(event);
                }
            }
            let after_batch = Some(after_batch).filter(|_| self.fragments.is_none());
            if let Some(reached) = resume_point(&self.events, after_batch) {
                self.reached = reached;
            }
            if self.events.last().is_none_or(|last| last.operation_type != "rename") {
                return Ok(self);
            }
        }
    }
}

/// The time that the slowest reader still reading has reached.
fn slowest(reached: &[Document], finished: &[Reader]) -> u32 {
    let is_reading = |number: usize| finished.iter().all(|reader| reader.number != number);
    let tokens = reached.iter().enumerate().filter(|(number, _)| is_reading(*number)).map(|(_, token)| token);
    tokens.filter_map(token_time).map(|time| time.time).min().unwrap_or(0)
}

/// Starts the next fetch of every waiting reader that is not too far ahead of the slowest.
fn submit(waiting: &mut Vec<Reader>, fetching: &mut JoinSet<Result<Reader, Failure>>, slowest: u32) {
    let is_near =
        |reader: &mut Reader| token_time(&reader.reached).is_none_or(|time| time.time.saturating_sub(slowest) <= MAX_READER_GAP_SECONDS);
    for reader in waiting.extract_if(.., is_near) {
        fetching.spawn(reader.fetch());
    }
}

/// What the events of a batch say about the collection
/// (`DecodingExecutorChangeStreamIndexManager.checkForInvalidatingEvent`).
fn lifecycle(events: &[Event], collection: &str) -> Lifecycle {
    let mut renamed_to = None;
    for event in events.iter().filter(|event| !event.is_document_change()) {
        let destination = event.to.as_ref().map(|to| &to.coll);
        match (event.operation_type.as_str(), destination, renamed_to.take()) {
            ("invalidate", _, new_name) => return Lifecycle::Reopen(event.id.clone(), new_name),
            (other, _, Some(_)) => {
                let message = format!("witnessed event of type {other} after RENAME, expected INVALIDATE");
                return Lifecycle::End(Failure::Resync(Cause::own(STREAM_EVENT, &message)));
            }
            ("drop" | "dropDatabase", ..) => return Lifecycle::End(Failure::Dropped),
            // Another collection was renamed over this one.
            ("rename", Some(to), _) if to == collection => return Lifecycle::End(Failure::Dropped),
            ("rename", Some(to), _) => renamed_to = Some(to.clone()),
            (other, ..) => {
                return Lifecycle::End(Failure::Resync(Cause::own(STREAM_EVENT, &format!("Unexpected operation type {other}"))));
            }
        }
    }
    Lifecycle::Continue
}

/// The events of readers that all ended at the same event about the collection: first the
/// changes of every reader, then that event once.
fn gather(readers: impl Iterator<Item = Vec<Event>>) -> Vec<Event> {
    let mut gathered = Vec::new();
    let mut about_collection = Vec::new();
    for events in readers {
        let (changes, others): (Vec<Event>, Vec<Event>) = events.into_iter().partition(Event::is_document_change);
        gathered.extend(changes);
        about_collection = others;
    }
    gathered.extend(about_collection);
    gathered
}

/// The token to resume after once the events are applied, `None` to keep the one before them
/// (`ChangeStreamIndexManager.getResumeInfo`, `SplitEventChangeStreamClient`). `after_batch`
/// is the batch's `postBatchResumeToken`, absent while a split event is incomplete: then only
/// the events before it can be resumed after.
fn resume_point(events: &[Event], after_batch: Option<Document>) -> Option<Document> {
    let ends_with_lifecycle = events.last().is_some_and(|last| !last.is_document_change());
    // A drop or rename is read again after a restart, together with its invalidate event,
    // because only the pair tells them apart.
    after_batch
        .filter(|_| !ends_with_lifecycle)
        .or_else(|| events.iter().rev().find(|event| event.is_document_change()).map(|event| event.id.clone()))
}

/// Reads the next batch. With `retryThrottledGetMoreOnSameCursor`, a `getMore` that mongod
/// shed before running it is sent again on the same cursor (`ChangeStreamThrottlingRetry`).
async fn next_batch(cursor: &mut Cursor) -> Result<Batch<Document>, Failure> {
    let mut retries = if super::flag("retryThrottledGetMoreOnSameCursor") { THROTTLED_RETRIES } else { 0 };
    loop {
        match cursor.more().await {
            Err(Failure::Transient(cause)) if retries > 0 && matches!(cause.code, 462 | 433) => {
                cause.count_overload("steadyState");
                retries -= 1;
            }
            batch => return batch,
        }
    }
}

/// Joins the fragments of an event that mongod split because it was too large
/// (`FragmentBuffer`). Returns the event once it is whole.
fn assemble(fragments: &mut Option<Document>, mut event: Document) -> Option<Document> {
    let Some(Bson::Document(split)) = event.remove("splitEvent") else {
        return Some(event);
    };
    let mut joined = fragments.take().unwrap_or_default();
    // The last fragment's `_id` is the resume token of the whole event.
    joined.extend(event);
    if split.get("fragment") == split.get("of") {
        return Some(joined);
    }
    *fragments = Some(joined);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, operation: &str) -> Event {
        bson::deserialize_from_document(doc! {"_id": {"_data": id}, "operationType": operation}).unwrap()
    }

    #[rstest::rstest]
    #[case::empty_batch(&[], true, Some("batch"))]
    #[case::changes(&[("1", "insert"), ("2", "update")], true, Some("batch"))]
    #[case::rename_at_the_end(&[("1", "insert"), ("2", "rename"), ("3", "invalidate")], true, Some("1"))]
    #[case::only_lifecycle_events(&[("2", "drop"), ("3", "invalidate")], true, None)]
    #[case::incomplete_split_event(&[("1", "insert"), ("2", "delete")], false, Some("2"))]
    #[case::incomplete_split_event_alone(&[], false, None)]
    fn resumes_after_what_was_applied(#[case] events: &[(&str, &str)], #[case] complete: bool, #[case] expected: Option<&str>) {
        let events: Vec<Event> = events.iter().map(|(id, operation)| event(id, operation)).collect();
        let reached = resume_point(&events, complete.then(|| doc! {"_data": "batch"}));
        assert_eq!(reached, expected.map(|id| doc! {"_data": id}));
    }

    fn events(operations: &[&str]) -> Vec<Event> {
        let events = operations.iter().enumerate().map(|(number, operation)| {
            // `rename:films` renames the collection to films.
            let (operation, to) = operation.split_once(':').unwrap_or((operation, ""));
            let id = doc! {"_data": number.to_string()};
            bson::deserialize_from_document(doc! {"_id": id, "operationType": operation, "to": {"db": "test", "coll": to}}).unwrap()
        });
        events.collect()
    }

    #[rstest::rstest]
    #[case::changes(&["insert", "delete"], "Continue")]
    #[case::renamed(&["insert", "rename:films", "invalidate"], r#"Reopen(Document({"_data": String("2")}), Some("films"))"#)]
    #[case::renamed_over(&["rename:movies", "invalidate"], "End(Dropped)")]
    #[case::dropped(&["insert", "drop", "invalidate"], "End(Dropped)")]
    #[case::invalidated(&["invalidate"], r#"Reopen(Document({"_data": String("0")}), None)"#)]
    #[case::change_after_rename(&["rename:films", "drop"], r#"End(Resync(Cause { code: -2, name: "", message: "witnessed event of type drop after RENAME, expected INVALIDATE" }))"#)]
    #[case::unknown(&["insert", "reshardCollection", "insert"], r#"End(Resync(Cause { code: -2, name: "", message: "Unexpected operation type reshardCollection" }))"#)]
    fn reads_what_happened_to_the_collection(#[case] operations: &[&str], #[case] expected: &str) {
        assert_eq!(format!("{:?}", lifecycle(&events(operations), "movies")), expected);
    }

    #[test]
    fn several_readers_deliver_every_change_and_the_rename_once() {
        let readers = [
            events(&["insert", "rename:films", "invalidate"]),
            events(&["rename:films", "invalidate"]),
            events(&["delete", "rename:films", "invalidate"]),
        ];
        let gathered: Vec<String> = gather(readers.into_iter()).into_iter().map(|event| event.operation_type).collect();
        assert_eq!(gathered, ["insert", "delete", "rename", "invalidate"]);
    }

    #[test]
    fn joins_the_fragments_of_a_split_event() {
        let mut fragments = None;
        let first = doc! {"_id": {"_data": "1"}, "splitEvent": {"fragment": 1, "of": 2}, "operationType": "update"};
        let second = doc! {"_id": {"_data": "2"}, "splitEvent": {"fragment": 2, "of": 2}, "fullDocument": {"_id": 1}};
        assert_eq!(assemble(&mut fragments, first), None);
        let whole = doc! {"_id": {"_data": "2"}, "operationType": "update", "fullDocument": {"_id": 1}};
        assert_eq!(assemble(&mut fragments, second), Some(whole));
        assert_eq!(assemble(&mut fragments, doc! {"operationType": "insert"}), Some(doc! {"operationType": "insert"}));
    }
}
