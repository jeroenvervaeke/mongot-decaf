//! More indexes than connections, against a stand-in for mongod.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use bson::{Document, doc};

use super::mongod::{Failure, Member, Mongod};
use super::*;
use crate::fake_mongod::{self, NOW, cursor, hello};
use crate::live::Change;
use crate::model::{CatalogEntry, IndexKey};
use crate::stored::{StoredDefinition, UnknownFields};

/// How long a `getMore` of a change stream waits for events, as mongod does.
const AWAIT: Duration = Duration::from_secs(1);
/// Long enough for a busy machine.
const LIMIT: Duration = Duration::from_secs(180);
/// Connections of a client that nobody gave a limit: the default of the driver.
const DRIVER_CONNECTIONS: usize = 10;

/// Every collection is empty and nothing ever changes.
#[derive(Default)]
struct FakeMongod {
    cursors: AtomicI64,
    reading: AtomicUsize,
    most_reading: AtomicUsize,
    /// How often each change stream was read.
    reads: Mutex<HashMap<i64, usize>>,
    /// The `batchSize` of the last `getMore`, -1 without one.
    batch_size: AtomicI64,
    /// Collection scans get no answer while this is on.
    holds_scans: AtomicBool,
    /// Collection scans that wait for an answer.
    held_scans: AtomicUsize,
}

impl fake_mongod::Answer for FakeMongod {
    async fn answer(&self, command: Document, address: SocketAddr) -> Document {
        match command.keys().next().unwrap().as_str() {
            "isMaster" | "hello" => hello(address),
            "listCollections" => cursor(0, vec![doc! {"name": "c", "type": "collection"}]),
            "replSetGetStatus" => doc! {"optimes": {"readConcernMajorityOpTime": {"ts": NOW}}},
            "aggregate" if command.contains_key("hint") => {
                self.held_scans.fetch_add(1, Ordering::Relaxed);
                while self.holds_scans.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                self.held_scans.fetch_sub(1, Ordering::Relaxed);
                cursor(0, Vec::new())
            }
            "aggregate" => {
                let first = command.get_array("pipeline").unwrap()[0].as_document().unwrap();
                let is_stream = first.contains_key("$changeStream");
                cursor(if is_stream { self.cursors.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 }, Vec::new())
            }
            "find" => {
                self.read().await;
                cursor(0, Vec::new())
            }
            "getMore" => {
                let id = command.get_i64("getMore").unwrap();
                self.batch_size.store(command.get_i32("batchSize").map_or(-1, i64::from), Ordering::Relaxed);
                self.read().await;
                *self.reads.lock().unwrap().entry(id).or_default() += 1;
                cursor(id, Vec::new())
            }
            _ => doc! {},
        }
    }
}

impl FakeMongod {
    /// Takes as long as a `getMore`, and counts how many do that at the same time.
    async fn read(&self) {
        let reading = self.reading.fetch_add(1, Ordering::Relaxed) + 1;
        self.most_reading.fetch_max(reading, Ordering::Relaxed);
        tokio::time::sleep(AWAIT).await;
        self.reading.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What the indexes of a test did.
#[derive(Default)]
struct Counts {
    /// How long an index takes to apply a batch.
    apply_time: Duration,
    steady: AtomicUsize,
    applied: AtomicUsize,
    applying: AtomicUsize,
    most_applying: AtomicUsize,
}

/// An index that only counts what it does.
struct Counting(Arc<Counts>);

impl Target for Counting {
    fn index_type(&self) -> &'static str {
        "search"
    }
    async fn position(&self) -> Option<Position> {
        None
    }
    async fn set_status(&mut self, status: Status, _message: Option<String>) {
        self.0.steady.fetch_add(usize::from(status == Status::Steady), Ordering::Relaxed);
    }
    async fn apply(&mut self, _changes: Vec<Change>, _position: Position) -> Result<u64, Failure> {
        let applying = self.0.applying.fetch_add(1, Ordering::Relaxed) + 1;
        self.0.most_applying.fetch_max(applying, Ordering::Relaxed);
        tokio::time::sleep(self.0.apply_time).await;
        self.0.applying.fetch_sub(1, Ordering::Relaxed);
        self.0.applied.fetch_add(1, Ordering::Relaxed);
        Ok(0)
    }
    async fn scan_finished(&mut self, _scan: &ScanPosition) -> Result<(), Failure> {
        Ok(())
    }
    async fn commit(&mut self, _position: Position) -> Result<(), Failure> {
        Ok(())
    }
    async fn clear(&mut self, _position: Option<Position>) {}
    async fn rebuild(&mut self, _reason: &str) -> Rebuild {
        Rebuild::InPlace
    }
}

struct Running {
    mongod: Arc<FakeMongod>,
    counts: Arc<Counts>,
    replicator: Arc<Replicator>,
}

impl Running {
    /// Replicates `count` indexes with the limits of `settings`, and with `connections` for
    /// initial syncs and for change streams, or one pool for both.
    async fn start(count: usize, settings: Settings, connections: [usize; 2], is_shared: bool) -> Self {
        Self::counting(count, settings, connections, is_shared, Counts::default()).await
    }

    async fn counting(count: usize, settings: Settings, [sync, streams]: [usize; 2], is_shared: bool, counts: Counts) -> Self {
        let (mongod, counts) = (Arc::new(FakeMongod::default()), Arc::new(counts));
        let replicator = replicator(&mongod, settings, [sync, streams], is_shared).await;
        let running = Self { mongod, counts, replicator };
        for _ in 0..count {
            drop(running.index());
        }
        running
    }

    /// Starts replicating one more index.
    fn index(&self) -> tokio::task::JoinHandle<()> {
        let key = IndexKey { collection_uuid: bson::Uuid::new(), index_name: "default".into() };
        let definition = doc! {"database": "test"};
        let entry = CatalogEntry { key, index_id: ObjectId::new(), schema_version: 1, definition, customer_definition: None };
        tokio::spawn(self.replicator.clone().run_in_id_order(Source::new(&entry, &[]), Counting(self.counts.clone())))
    }

    fn steady(&self) -> usize {
        self.counts.steady.load(Ordering::Relaxed)
    }

    /// Once every index is steady: the most that did `what` at the same time during a few reads.
    async fn most_at_once(&self, count: usize, what: impl Fn(&Self) -> &AtomicUsize) -> usize {
        assert!(self.until(LIMIT, |running| running.steady() == count).await, "{} of {count}", self.steady());
        what(self).store(0, Ordering::Relaxed);
        tokio::time::sleep(4 * AWAIT).await;
        what(self).load(Ordering::Relaxed)
    }

    async fn until(&self, limit: Duration, is_done: impl Fn(&Self) -> bool) -> bool {
        let start = Instant::now();
        while !is_done(self) {
            if start.elapsed() > limit {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }
}

/// A replicator that reads from `mongod`, with `connections` for initial syncs and for change
/// streams, or one pool for both.
async fn replicator(mongod: &Arc<FakeMongod>, settings: Settings, [sync, streams]: [usize; 2], is_shared: bool) -> Arc<Replicator> {
    let address = fake_mongod::start(mongod.clone()).await;
    let client = |connections| fake_mongod::client(address, connections);
    let sync = client(sync);
    let member = Member::new(address.ip().to_string(), sync.clone(), Mongod::new(if is_shared { sync } else { client(streams) }));
    Arc::new(Replicator::new(SyncSource::fixed(member), settings, Path::new("/nonexistent")))
}

fn limits(initial_syncs: usize, change_streams: usize) -> Settings {
    Settings {
        concurrent_initial_syncs: initial_syncs,
        concurrent_change_streams: change_streams,
        embedding_get_mores: change_streams,
        ..Settings::of_tests()
    }
}

#[rstest::rstest]
#[case::defaults(300, limits(2, 48))]
#[case::one_of_each(300, limits(1, 1))]
#[case::a_thousand(1000, limits(2, 48))]
#[tokio::test(flavor = "multi_thread")]
async fn every_index_becomes_steady_however_many_there_are(#[case] count: usize, #[case] settings: Settings) {
    let streams = settings.concurrent_change_streams;
    let connections = [settings.sync_connections(), streams];
    let running = Running::start(count, settings, connections, false).await;
    assert!(running.until(LIMIT, |running| running.steady() == count).await, "{} of {count}", running.steady());
    assert!(running.mongod.most_reading.load(Ordering::Relaxed) <= streams + connections[0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_initial_sync_counts_the_host_it_reads_from() {
    let running = Running::start(3, limits(2, 48), [DRIVER_CONNECTIONS; 2], false).await;
    assert!(running.until(LIMIT, |running| running.steady() == 3).await);
    let syncs = crate::metrics::counter("initialsync.dispatcher.syncSource", &[("hostName", "127.0.0.1")]);
    assert!(syncs.get() >= 3, "{}", syncs.get());
}

/// What went wrong before change streams had connections and a limit of their own.
#[tokio::test(flavor = "multi_thread")]
async fn change_streams_that_share_the_connections_of_initial_syncs_starve_them() {
    let running = Running::start(300, limits(2, usize::MAX >> 4), [DRIVER_CONNECTIONS; 2], true).await;
    assert!(!running.until(Duration::from_secs(5), |running| running.steady() > 60).await);
    assert!(running.until(LIMIT, |running| running.steady() >= DRIVER_CONNECTIONS).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_change_stream_has_its_turn() {
    let running = Running::start(60, limits(2, 10), [10, 10], false).await;
    let reads = || running.mongod.reads.lock().unwrap().clone();
    assert!(running.until(LIMIT, |_| reads().len() >= 60).await);
    let before = reads();
    let turns = || -> Vec<usize> {
        let now = reads();
        before.iter().map(|(cursor, earlier)| now[cursor] - earlier).collect()
    };
    // The stream of every index; the ones that initial syncs read before are closed.
    let following = || turns().into_iter().filter(|turns| *turns > 0).collect::<Vec<_>>();
    assert!(running.until(LIMIT, |_| following().len() == 60 && following().iter().all(|turns| *turns >= 2)).await);
    assert!(following().iter().all(|turns| *turns <= 4), "{:?}", following());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_sends_no_more_requests_at_once_than_it_has_connections() {
    let mongod = Arc::new(FakeMongod::default());
    let client = Mongod::new(fake_mongod::client(fake_mongod::start(mongod.clone()).await, 3));
    let request = || client.run::<Document>("test", doc! {"find": "c"}, None);
    futures::future::join_all((0..7).map(|_| request())).await.into_iter().for_each(|reply| drop(reply.unwrap()));
    assert_eq!(mongod.most_reading.load(Ordering::Relaxed), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_more_synonym_collections_are_read_at_once_than_there_are_slots() {
    let mongod = Arc::new(FakeMongod::default());
    let client = Mongod::new(fake_mongod::client(fake_mongod::start(mongod.clone()).await, 20));
    let definition = doc! {
        "type": "search", "indexID": ObjectId::new(), "name": "default", "database": "test", "lastObservedCollectionName": "c",
        "collectionUUID": bson::Uuid::new(), "mappings": {"dynamic": true},
        "synonyms": [{"name": "s", "analyzer": "lucene.standard", "source": {"collection": "s"}}],
    };
    let slots = Slots::new("a synonym sync of this test", 2);
    for _ in 0..6 {
        let key = IndexKey { collection_uuid: bson::Uuid::new(), index_name: "default".into() };
        let entry =
            CatalogEntry { key, index_id: ObjectId::new(), schema_version: 1, definition: definition.clone(), customer_definition: None };
        let stored = StoredDefinition::parse(&definition, UnknownFields::Reject).unwrap();
        let (client, slots, index) = (client.clone(), slots.clone(), LiveIndex::new(entry, stored, 0, Default::default()));
        tokio::spawn(async move { synonyms::sync(&client, &slots, &index).await });
    }
    let start = Instant::now();
    while mongod.most_reading.load(Ordering::Relaxed) < 2 {
        assert!(start.elapsed() < LIMIT);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(2 * AWAIT).await;
    assert_eq!(mongod.most_reading.load(Ordering::Relaxed), 2);
}

#[rstest::rstest]
#[case::two(2)]
#[case::eight(8)]
#[tokio::test(flavor = "multi_thread")]
async fn no_more_batches_of_views_are_written_at_once_than_there_are_indexing_threads(#[case] threads: usize) {
    let settings = Settings { indexing_threads: Some(threads), ..limits(2, 20) };
    let counts = Counts { apply_time: AWAIT, ..Counts::default() };
    let running = Running::counting(20, settings, [10, 20], false, counts).await;
    assert_eq!(running.most_at_once(20, |running| &running.counts.most_applying).await, threads);
}

#[rstest::rstest]
#[case::two(2)]
#[case::six(6)]
#[tokio::test(flavor = "multi_thread")]
async fn no_more_auto_embedding_streams_fetch_at_once_than_max_in_flight_embedding_get_mores(#[case] get_mores: usize) {
    let settings = Settings { embedding_get_mores: get_mores, ..limits(2, 20) };
    let running = Running::start(20, settings, [10, 20], false).await;
    assert_eq!(running.most_at_once(20, |running| &running.mongod.most_reading).await, get_mores);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_batch_is_applied_while_its_events_wait_to_be_decoded() {
    let settings = Settings { decoding_threads: 1, ..limits(2, 10) };
    let running = Running::start(10, settings, [10, 10], false).await;
    assert!(running.until(LIMIT, |running| running.steady() == 10).await);
    let applied = || running.counts.applied.load(Ordering::Relaxed);
    let turn = running.replicator.decoding.take().await.unwrap();
    tokio::time::sleep(AWAIT / 2).await;
    let before = applied();
    tokio::time::sleep(2 * AWAIT).await;
    assert_eq!(applied(), before);
    drop(turn);
    assert!(running.until(LIMIT, |_| applied() > before).await);
}

#[rstest::rstest]
#[case::mongods_default(None, -1)]
#[case::of_the_config(Some(7), 7)]
#[tokio::test(flavor = "multi_thread")]
async fn get_mores_ask_for_the_batch_size_of_the_config(#[case] size: Option<i32>, #[case] expected: i64) {
    let settings = Settings { get_more_batch_size: size, ..limits(1, 1) };
    let running = Running::start(1, settings, [4, 1], false).await;
    assert!(running.until(LIMIT, |running| running.mongod.reads.lock().unwrap().values().sum::<usize>() >= 2).await);
    assert_eq!(running.mongod.batch_size.load(Ordering::Relaxed), expected);
}

/// An update drops a build whose collection scan waits for mongod by aborting its task
/// (`Generation::drop`). Java signals the scan and waits for that answer, and crashes after a
/// minute (`InitialSyncManager.awaitShutdown`).
#[tokio::test(flavor = "multi_thread")]
async fn a_build_dropped_while_its_scan_waits_for_mongod_ends_at_once_and_frees_its_turn() {
    let running = Running::start(0, limits(1, 1), [4, 1], false).await;
    running.mongod.holds_scans.store(true, Ordering::Relaxed);
    let dropped = running.index();
    assert!(running.until(LIMIT, |running| running.mongod.held_scans.load(Ordering::Relaxed) == 1).await);
    dropped.abort();
    assert!(tokio::time::timeout(Duration::from_secs(1), dropped).await.is_ok_and(|ended| ended.is_err_and(|e| e.is_cancelled())));
    // The only initial sync turn is free again, while the dropped scan still has no answer.
    drop(running.index());
    assert!(running.until(Duration::from_secs(5), |running| running.mongod.held_scans.load(Ordering::Relaxed) == 2).await);
    running.mongod.holds_scans.store(false, Ordering::Relaxed);
    assert!(running.until(LIMIT, |running| running.steady() == 1).await);
}
