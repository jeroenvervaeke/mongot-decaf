//! Cursors: the results of a query, kept between its first batch and the getMores that follow.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use bson::RawDocumentBuf;
use serde::{Deserialize, Serialize};

use crate::errors::CommandError;
use crate::features::Execution;
use crate::live::LiveIndex;
use crate::metrics::index::INDEXES;
use crate::metrics::server::SERVER;
use crate::stop::{self, Reason, Stop};

/// `BatchSizeStrategy.DEFAULT_BATCH_SIZE`: mongod's first batch on unsharded clusters.
const DEFAULT_BATCH_SIZE: u32 = 101;
/// `BsonArrayBuilder`: an empty array, and the type byte and terminator of an element's key.
const ARRAY_OVERHEAD_BYTES: usize = 5;
const ELEMENT_OVERHEAD_BYTES: usize = 2;
/// Rows are made in steps of this many, because a batch of large ones ends at its size limit.
const ROWS_AT_ONCE: usize = 1024;

/// `cursorOptions`: what mongod asks of the cursor and of its next batch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
pub struct CursorOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs_requested: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<u32>,
    #[serde(default)]
    pub requires_search_sequence_token: bool,
}

/// The `cursor` document of a reply: one batch. The id is 0 once the cursor is exhausted.
#[derive(Debug, Serialize)]
pub struct Batch {
    pub id: i64,
    #[serde(rename = "nextBatch")]
    pub next_batch: Vec<RawDocumentBuf>,
    pub ns: String,
    /// `meta` or `results` in an intermediate reply.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
}

/// Where the rows of a cursor come from.
pub enum Rows {
    /// Every row is there from the start.
    Ready(std::vec::IntoIter<RawDocumentBuf>),
    /// The query makes its rows from the index as it was when the query came, so later changes to
    /// the index do not show.
    Query(Box<Execution>),
}

impl Rows {
    /// The next rows, at most `count`; fewer when no more follow.
    fn next(&mut self, count: usize) -> Result<Vec<RawDocumentBuf>, String> {
        match self {
            Self::Ready(rows) => Ok(rows.by_ref().take(count).collect()),
            Self::Query(query) => query.rows(count),
        }
    }
}

/// The remaining results of one query.
pub struct Cursor {
    rows: Rows,
    /// Rows that were made and did not fit in the last batch.
    ready: VecDeque<RawDocumentBuf>,
    namespace: String,
    /// How many rows the next batch asks for.
    batch_size: u32,
    /// Neither option was given when the cursor opened: the size grows by `n^1.03` per batch.
    growing: bool,
    stored_source: bool,
    /// Of the last batch; 0 before the first one.
    average_row_bytes: usize,
    /// The index the rows came from; `None` when no index answered.
    index: Option<Arc<LiveIndex>>,
    last_used: Instant,
    /// What the query took before its first batch.
    pub spent: Duration,
    /// The batches of rows from the index so far.
    batches: u64,
}

impl Cursor {
    pub fn new(rows: Rows, namespace: String, options: CursorOptions, stored_source: bool, index: Option<Arc<LiveIndex>>) -> Self {
        Self {
            rows,
            ready: VecDeque::new(),
            namespace,
            batch_size: options.first_batch(stored_source),
            growing: options.docs_requested.or(options.batch_size).is_none(),
            stored_source,
            average_row_bytes: 0,
            index,
            last_used: Instant::now(),
            spent: Duration::ZERO,
            batches: 0,
        }
    }

    /// The next rows that fit in `limit` bytes as a BSON array, and whether the cursor is
    /// exhausted: the index had fewer rows than asked for and all of them fit.
    fn next_batch(&mut self, limit: usize, options: CursorOptions) -> Result<(Vec<RawDocumentBuf>, bool), String> {
        let initial = self.batch_size;
        self.batch_size = if self.growing { grown(initial) } else { options.size(self.stored_source).unwrap_or(initial) };
        // The first batch is cut from the rows the initial search asked for; later ones ask
        // for no more rows than the limit can hold.
        let (wanted, fits) = match self.average_row_bytes {
            0 => (initial, usize::MAX),
            average => (self.batch_size, limit / average),
        };
        let wanted = usize::try_from(wanted).map_or(fits, |wanted| wanted.min(fits));
        let (mut total, mut batch) = (ARRAY_OVERHEAD_BYTES, Vec::new());
        while batch.len() < wanted {
            if self.ready.is_empty() {
                self.ready.extend(self.rows.next(ROWS_AT_ONCE.min(wanted - batch.len()))?);
            }
            let Some(row) = self.ready.pop_front() else {
                return Ok((batch, true));
            };
            total += row.as_bytes().len() + batch.len().max(1).to_string().len() + ELEMENT_OVERHEAD_BYTES;
            if total > limit {
                self.ready.push_front(row);
                break;
            }
            batch.push(row);
            self.average_row_bytes = total / batch.len();
        }
        self.last_used = Instant::now();
        Ok((batch, false))
    }
}

impl CursorOptions {
    /// How many rows the first batch asks for.
    pub fn first_batch(self, stored_source: bool) -> u32 {
        self.size(stored_source).unwrap_or(DEFAULT_BATCH_SIZE)
    }

    /// `BatchSizeStrategy.adjust`. The deprecated `docsRequested` is raised by 6.4% to cover
    /// orphans and deletes, unless whole documents are returned, and kept within bounds.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::as_conversions,
        reason = "batch sizes are small positive numbers; Java truncates the same way"
    )]
    fn size(self, stored_source: bool) -> Option<u32> {
        let raised = |docs: u32| if stored_source { docs } else { (1.064 * f64::from(docs)).ceil() as u32 };
        self.docs_requested.map(|docs| raised(docs).clamp(10, 324_768)).or(self.batch_size)
    }
}

/// `MongotCursorNotFoundException`.
fn not_found(id: i64) -> CommandError {
    format!("cursorId: {id}").into()
}

/// `ExponentiallyIncreasingBatchSizeStrategy`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::as_conversions,
    reason = "batch sizes are small positive numbers; Java truncates the same way"
)]
fn grown(size: u32) -> u32 {
    f64::from(size).powf(1.03) as u32
}

/// Every open cursor of the process. Each has a lock of its own, for while it makes its rows.
pub struct Cursors {
    last_id: AtomicI64,
    open: Mutex<HashMap<i64, Arc<Mutex<Cursor>>>>,
}

impl Default for Cursors {
    /// Ids start at a random point, so a cursor opened after a restart is unlikely to reuse an
    /// id that mongod still holds from before it.
    fn default() -> Self {
        let random = bson::oid::ObjectId::new().bytes();
        let start = random.last_chunk().map_or(1, |bytes| i64::from_le_bytes(*bytes));
        Self { last_id: AtomicI64::new(start & (i64::MAX >> 1)), open: Mutex::default() }
    }
}

/// The batches of a query count once its cursor is gone (`MeteredBatchProducer.close`).
impl Drop for Cursor {
    fn drop(&mut self) {
        if self.batches > 0 {
            INDEXES.batches_per_query.record(self.batches);
        }
    }
}

impl Cursors {
    /// Registers the cursor and returns its id, which is positive.
    pub fn open(&self, cursor: Cursor) -> i64 {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.with(|open| open.insert(id, Arc::new(Mutex::new(cursor))));
        id
    }

    /// The cursor's next batch. An exhausted cursor is closed.
    pub fn next_batch(&self, id: i64, limit: usize, options: CursorOptions, kind: Option<&'static str>) -> Result<Batch, CommandError> {
        let cursor = self.with(|open| open.get(&id).cloned()).ok_or_else(|| not_found(id))?;
        let mut cursor = cursor.lock().map_err(|_poisoned| not_found(id))?;
        let started = Instant::now();
        let (next_batch, exhausted) = cursor.next_batch(limit, options)?;
        if let (Some(index), false) = (&cursor.index, kind == Some("meta")) {
            if let Some((count, time)) = &index.meters.batches_read {
                count.inc();
                time.record(cursor.spent + started.elapsed());
            }
            INDEXES.record_batch(next_batch.len(), next_batch.iter().map(|row| row.as_bytes().len()).sum());
            if cursor.batches == 0 && options.docs_requested.is_some() {
                INDEXES.extractable_limit_queries.inc();
            }
            cursor.batches += 1;
        }
        cursor.spent = Duration::ZERO;
        if exhausted {
            self.kill(id);
        }
        Ok(Batch { id: if exhausted { 0 } else { id }, next_batch, ns: cursor.namespace.clone(), kind })
    }

    /// The cursor's next batch, or why `stop` ended it. A cursor whose batch stopped is closed,
    /// since the batch may have skipped rows.
    pub fn next_batch_within(
        &self,
        stop: Stop,
        id: i64,
        limit: usize,
        options: CursorOptions,
        kind: Option<&'static str>,
    ) -> Result<Result<Batch, CommandError>, Reason> {
        stop::within(stop, || self.next_batch(id, limit, options, kind)).inspect_err(|_| self.kill(id))
    }

    pub fn kill(&self, id: i64) {
        self.with(|open| open.remove(&id));
    }

    #[cfg(test)]
    pub fn tracked(&self) -> usize {
        self.with(|open| Some(open.len())).unwrap_or(0)
    }

    /// Kills the cursors that were not used for `idle`, and those whose index is not `live`.
    pub fn sweep(&self, idle: Duration, live: &[Arc<LiveIndex>]) {
        let alive = |index: &Arc<LiveIndex>| live.iter().any(|live| Arc::ptr_eq(live, index));
        let is_kept = |cursor: &Cursor| cursor.last_used.elapsed() < idle && cursor.index.as_ref().is_none_or(alive);
        self.with(|open| {
            open.retain(|_, cursor| match cursor.try_lock() {
                Ok(cursor) => is_kept(&cursor),
                // It is in use, or a panic left it in the middle of a batch.
                Err(locked) => matches!(locked, TryLockError::WouldBlock),
            });
            Some(())
        });
    }

    fn with<T>(&self, action: impl FnOnce(&mut HashMap<i64, Arc<Mutex<Cursor>>>) -> Option<T>) -> Option<T> {
        let mut open = self.open.lock().ok()?;
        let outcome = action(&mut open);
        SERVER.cursors.set_count(open.len());
        outcome
    }
}

#[cfg(test)]
mod tests {
    use bson::rawdoc;
    use rstest::rstest;

    use super::*;

    const NONE: CursorOptions = CursorOptions { docs_requested: None, batch_size: None, requires_search_sequence_token: false };

    fn batch_size(size: u32) -> CursorOptions {
        CursorOptions { batch_size: Some(size), ..NONE }
    }

    fn docs_requested(docs: u32) -> CursorOptions {
        CursorOptions { docs_requested: Some(docs), ..NONE }
    }

    fn cursor(rows: usize, options: CursorOptions) -> Cursor {
        let rows: Vec<RawDocumentBuf> = (0..rows).map(|_| rawdoc! {"_id": 1}).collect();
        Cursor::new(Rows::Ready(rows.into_iter()), "db.c".to_owned(), options, false, None)
    }

    #[test]
    fn a_first_batch_that_asks_for_documents_counts_as_an_extractable_limit() {
        let cursors = Cursors::default();
        let index = Some(crate::replication::index_with(bson::oid::ObjectId::new()));
        let rows = |count| Rows::Ready(vec![rawdoc! {"_id": 1}; count].into_iter());
        let asked = CursorOptions { docs_requested: Some(2), ..NONE };
        let id = cursors.open(Cursor::new(rows(5), "db.c".to_owned(), asked, false, index));
        let before = INDEXES.extractable_limit_queries.get();
        cursors.next_batch(id, 1 << 20, asked, None).unwrap();
        assert!(INDEXES.extractable_limit_queries.get() > before);
    }

    #[test]
    fn the_batches_of_a_query_count_when_its_cursor_is_gone() {
        let mut searched = cursor(3, NONE);
        searched.batches = 3;
        let (count, sum) = (INDEXES.batches_per_query.count(), INDEXES.batches_per_query.sum());
        drop(searched);
        assert!(INDEXES.batches_per_query.count() > count && INDEXES.batches_per_query.sum() >= sum + 3.0);
    }

    fn sizes(cursor: &mut Cursor, limit: usize, options: &[CursorOptions]) -> Vec<(usize, bool)> {
        options.iter().map(|o| cursor.next_batch(limit, *o).unwrap()).map(|(rows, exhausted)| (rows.len(), exhausted)).collect()
    }

    #[rstest]
    #[case::grows_from_101(300, &[NONE, batch_size(5), NONE], &[(101, false), (132, false), (67, true)])]
    #[case::a_full_last_batch_leaves_it_open(101, &[NONE, NONE], &[(101, false), (0, true)])]
    #[case::batch_size_is_kept_until_changed(
        60,
        &[batch_size(10), batch_size(25), NONE, NONE],
        &[(10, false), (25, false), (25, false), (0, true)]
    )]
    #[case::docs_requested_is_oversubscribed_with_a_floor_of_ten(
        60,
        &[docs_requested(20), docs_requested(5), docs_requested(0), docs_requested(100)],
        &[(22, false), (10, false), (10, false), (18, true)]
    )]
    fn batch_sizes(#[case] rows: usize, #[case] options: &[CursorOptions], #[case] expected: &[(usize, bool)]) {
        assert_eq!(sizes(&mut cursor(rows, options[0]), usize::MAX, options), expected);
    }

    #[test]
    fn a_batch_stops_at_the_byte_limit_and_the_next_one_asks_for_what_fits() {
        // An `{_id: 1}` row takes 14 bytes and 3 more as an array element.
        let limit = ARRAY_OVERHEAD_BYTES + 4 * 17;
        let batches = sizes(&mut cursor(6, NONE), limit, &[NONE, NONE]);
        assert_eq!(batches, [(4, false), (2, true)]);
    }

    #[test]
    fn a_cursor_that_panicked_is_not_found_and_swept() {
        let cursors = Cursors::default();
        let id = cursors.open(cursor(200, NONE));
        let broken = cursors.with(|open| open.get(&id).cloned()).unwrap();
        std::thread::spawn(move || {
            let _locked = broken.lock();
            panic!("in the middle of a batch");
        })
        .join()
        .unwrap_err();
        assert!(cursors.next_batch(id, usize::MAX, NONE, None).is_err());
        cursors.sweep(Duration::MAX, &[]);
        assert_eq!(cursors.tracked(), 0);
    }

    #[test]
    fn a_batch_whose_stream_is_cancelled_closes_its_cursor() {
        let cursors = Cursors::default();
        let (open, cancelled) = (cursors.open(cursor(300, NONE)), cursors.open(cursor(300, NONE)));
        let stop = |cancelled: bool| Stop::new(Arc::new(cancelled.into()), None);
        let batch = cursors.next_batch_within(stop(false), open, usize::MAX, NONE, None).unwrap().unwrap();
        assert_eq!((batch.id, batch.next_batch.len()), (open, 101));
        let stopped = cursors.next_batch_within(stop(true), cancelled, usize::MAX, NONE, None);
        assert_eq!(stopped.err(), Some(Reason::Cancelled));
        assert!(cursors.next_batch(cancelled, usize::MAX, NONE, None).is_err(), "the cursor is closed");
        assert!(cursors.next_batch(open, usize::MAX, NONE, None).is_ok(), "other cursors stay open");
    }

    #[test]
    fn an_exhausted_or_killed_cursor_is_not_found() {
        let cursors = Cursors::default();
        let exhausted = cursors.open(cursor(1, NONE));
        let killed = cursors.open(cursor(200, NONE));
        assert!(exhausted > 0 && killed != exhausted);
        assert_eq!(cursors.next_batch(exhausted, usize::MAX, NONE, None).unwrap().id, 0);
        assert_eq!(cursors.next_batch(killed, usize::MAX, NONE, None).unwrap().id, killed);
        cursors.kill(killed);
        for id in [exhausted, killed] {
            let error = cursors.next_batch(id, usize::MAX, NONE, None).unwrap_err();
            assert_eq!(error.to_string(), format!("cursorId: {id}"));
        }
        assert_eq!(cursors.tracked(), 0);
    }

    #[test]
    fn an_idle_cursor_is_swept() {
        let cursors = Cursors::default();
        cursors.open(cursor(200, NONE));
        cursors.sweep(Duration::from_secs(60), &[]);
        assert_eq!(cursors.tracked(), 1);
        cursors.sweep(Duration::ZERO, &[]);
        assert_eq!(cursors.tracked(), 0);
    }
}
