//! The view writer against a stand-in mongod and a stand-in embedding provider.

use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use bson::oid::ObjectId;

use super::*;
use crate::bsonx::Context;
use crate::config::{HeapPercent, MaterializedView};
use crate::definition::{self, IndexKind};
use crate::embedding::stand_in::{self, Requests};
use crate::fake_mongod::{self, cursor, hello};

/// A mongod whose collections are empty, and that records the commands it got and the
/// statements of each update of a view.
#[derive(Default)]
struct FakeMongod {
    written: Mutex<Vec<usize>>,
    commands: Mutex<Vec<String>>,
    statements: Mutex<Vec<Document>>,
    finds: Mutex<Vec<Document>>,
}

impl fake_mongod::Answer for FakeMongod {
    async fn answer(&self, command: Document, address: SocketAddr) -> Document {
        self.commands.lock().unwrap().extend(command.keys().next().cloned());
        match command.keys().next().map(String::as_str) {
            Some("isMaster" | "hello") => hello(address),
            Some("find") => {
                self.finds.lock().unwrap().push(command);
                cursor(0, Vec::new())
            }
            Some("update") => {
                let updates = command.get_array("updates").map_or(0, Vec::len);
                if command.get_str("update").is_ok_and(|collection| collection != "auto_embedding_leases") {
                    self.written.lock().unwrap().push(updates);
                    let statements = command.get_array("updates").into_iter().flatten().filter_map(Bson::as_document).cloned();
                    self.statements.lock().unwrap().extend(statements);
                }
                doc! {"n": updates as i32, "nModified": 0}
            }
            _ => doc! {"n": 0},
        }
    }
}

struct Running {
    mongod: Arc<FakeMongod>,
    provider: Arc<Requests>,
    writer: ViewWriter,
}

impl Running {
    /// A writer whose budgets are `global` and `per_batch` percent of `memory` bytes.
    async fn start(global: i32, per_batch: i32, memory: u64) -> Self {
        let (mongod, provider) = (Arc::new(FakeMongod::default()), Arc::new(Requests::default()));
        let client = fake_mongod::client(fake_mongod::start(mongod.clone()).await, 4);
        let view = MaterializedView {
            global_memory_budget_heap_percent: Some(HeapPercent(global)),
            per_batch_memory_budget_heap_percent: Some(HeapPercent(per_batch)),
            ..MaterializedView::default()
        };
        let access = Arc::new(ViewAccess {
            embedder: Arc::new(stand_in::embedder(stand_in::provider(provider.clone()).await, 4)),
            mongod: Mongod::new(client.clone()),
            store: Store::new(&client),
            leases: Leases::new(&client),
            limiter: RateLimiter::new(&None),
            budget: Arc::new(MemoryBudget::new(&view, memory)),
        });
        let name = view::name(ObjectId::new(), &definition());
        let writer = ViewWriter {
            access,
            requests: TaskTracker::new(),
            definition: definition(),
            lease: Lease::new(&name, (bson::Uuid::new(), "c"), "0", doc! {}),
            database: "test".to_owned(),
            version: "0".to_owned(),
            status: watch::channel(Detail::new(Status::Steady, None)).0,
            meters: Arc::new(ViewMeters::new("6b43", 0, &name, "vector_search_auto_embedding")),
            name,
            scan: None,
        };
        Self { mongod, provider, writer }
    }

    async fn apply(&mut self) -> Result<(), Failure> {
        let changes = documents().into_iter().map(Change::Upsert).collect();
        self.writer.apply(changes, Position::Steady("c".to_owned(), doc! {"_data": "8200"})).await.map(drop)
    }
}

const DOCUMENTS: usize = 5;

fn definition() -> AutoEmbedding {
    crate::models::register();
    let embed = doc! {"type": "autoEmbed", "path": "text", "model": "voyage-4", "modality": "text", "numDimensions": 256};
    definition::parse(IndexKind::VectorSearch, &doc! {"fields": [embed]}, &Context::root()).unwrap().auto_embedding().unwrap()
}

fn documents() -> Vec<Document> {
    (0..DOCUMENTS as i32).map(|id| doc! {"_id": id, "text": format!("text {id}")}).collect()
}

/// The bytes that the budget counts for one document.
fn document_bytes() -> u64 {
    budget::estimate(documents().iter().take(1), &definition().fields)
}

#[rstest::rstest]
#[case::within_its_budget(50, 1_000_000, &[DOCUMENTS])]
#[case::two_documents_at_a_time(1, 100 * (2 * document_bytes() + 1), &[2, 2, 1])]
#[tokio::test]
async fn a_batch_above_the_per_batch_budget_is_written_in_parts(#[case] per_batch: i32, #[case] memory: u64, #[case] expected: &[usize]) {
    let mut running = Running::start(100, per_batch, memory).await;
    running.apply().await.unwrap();
    assert_eq!(*running.mongod.written.lock().unwrap(), expected);
    assert_eq!(running.provider.most.load(Ordering::Relaxed), 1, "the parts are embedded one after the other");
}

#[tokio::test]
async fn a_batch_above_the_global_budget_fails_for_a_moment_and_succeeds_once_memory_is_free() {
    let mut running = Running::start(1, 100, 100 * DOCUMENTS as u64 * document_bytes()).await;
    let other_batch = running.writer.access.budget.reserve(1).unwrap();
    let Err(Failure::Transient(cause)) = running.apply().await else { panic!("the batch is not refused") };
    assert_eq!(cause.message, MEMORY_BUDGET_EXCEEDED);
    assert!(running.mongod.written.lock().unwrap().is_empty());
    drop(other_batch);
    running.apply().await.unwrap();
    assert_eq!(*running.mongod.written.lock().unwrap(), [DOCUMENTS]);
}

#[tokio::test]
async fn a_change_is_written_without_reading_the_view_and_an_update_of_some_texts_embeds_only_those() {
    let mut running = Running::start(100, 50, 1_000_000).await;
    let changes = vec![
        Change::Upsert(doc! {"_id": 1, "text": "one"}),
        Change::Partial(doc! {"_id": 2, "text": "two"}, vec!["text".to_owned()]),
        Change::Partial(doc! {"_id": 3, "text": "three"}, Vec::new()),
    ];
    running.writer.apply(changes, Position::Steady("c".to_owned(), doc! {"_data": "8200"})).await.unwrap();
    assert!(!running.mongod.commands.lock().unwrap().iter().any(|command| command == "find"));
    let mut inputs = running.provider.inputs.lock().unwrap().clone();
    inputs.iter_mut().for_each(|input| input.sort());
    assert_eq!(inputs, [vec!["one".to_owned(), "two".to_owned()]]);
    let statements = running.mongod.statements.lock().unwrap().clone();
    let shape = |statement: &Document| {
        let update = statement.get_document("u").unwrap();
        let set = update.get_document("$set").ok().map(|set| set.keys().cloned().collect::<Vec<_>>());
        (statement.get_document("q").unwrap().clone(), statement.get_bool("upsert").ok(), set, update.contains_key("_autoEmbed"))
    };
    let set = |keys: &[&str]| Some(keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>());
    assert_eq!(
        statements.iter().map(shape).collect::<Vec<_>>(),
        [
            (doc! {"_id": 1}, Some(true), None, true),
            (doc! {"_id": 2}, None, set(&["_autoEmbed.text", "_autoEmbed._hash.text"]), false),
            (doc! {"_id": 3}, None, set(&[]), false),
        ]
    );
}

/// `getFindCommandClient`: a scan cursor reads from the last document compared again, so its
/// first page includes that document in the view too, and later pages start after it. A scan
/// that resumes at the last document of the collection reads that document.
#[tokio::test]
async fn the_view_is_read_from_the_last_compared_document_on_the_first_page_of_a_scan() {
    let mut running = Running::start(100, 50, 1_000_000).await;
    let batch =
        |ids: [i32; 2]| ids.map(|id| Change::Upsert(doc! {"_id": id, "text": format!("text {id}")})).into_iter().collect::<Vec<_>>();
    let at = |id: i32| Position::InitialSync(READ_AFTER, ScanPosition::Id(Bson::Int32(id)));
    let sync = running.writer.access.mongod.clone();
    running.writer.scan_opened(&sync, READ_AFTER);
    running.writer.apply(batch([0, 1]), at(1)).await.unwrap();
    running.writer.scan_opened(&sync, READ_AFTER);
    running.writer.apply(batch([1, 2]), at(2)).await.unwrap();
    running.writer.apply(batch([3, 4]), at(4)).await.unwrap();
    running.writer.scan_opened(&sync, READ_AFTER);
    running.writer.apply(vec![Change::Upsert(doc! {"_id": 4, "text": "text 4"})], at(4)).await.unwrap();
    let range = |find: &Document| {
        let bounds = find.get_document("filter").unwrap().get_array("$and").unwrap();
        let bound = |at: usize| {
            let (operator, operands) = bounds[at].as_document().unwrap().get_document("$expr").unwrap().iter().next().unwrap();
            (operator.clone(), operands.as_array().unwrap()[1].as_document().unwrap().get("$literal").cloned().unwrap())
        };
        (bound(0), bound(1))
    };
    let finds = running.mongod.finds.lock().unwrap().clone();
    let op = |operator: &str, id: Bson| (operator.to_owned(), id);
    assert_eq!(
        finds.iter().map(range).collect::<Vec<_>>(),
        [
            (op("$gte", Bson::MinKey), op("$lte", Bson::Int32(1))),
            (op("$gte", Bson::Int32(1)), op("$lte", Bson::Int32(2))),
            (op("$gt", Bson::Int32(2)), op("$lte", Bson::Int32(4))),
            (op("$gte", Bson::Int32(4)), op("$lte", Bson::Int32(4))),
        ]
    );
    assert!(
        finds
            .iter()
            .all(|find| find.get("sort") == Some(&Bson::from(doc! {"_id": 1})) && find.get("hint") == Some(&Bson::from(doc! {"_id": 1})))
    );
    let read_concern = Bson::from(doc! {"level": "majority", "afterClusterTime": READ_AFTER});
    assert!(finds.iter().all(|find| find.get("readConcern") == Some(&read_concern)));
}

/// The window of the last batch of a scan reaches the end of the view, so it also finds what
/// the collection no longer has after its last document. An empty last batch reads that window
/// when the scan is finished.
#[rstest::rstest]
#[case::with_documents(true)]
#[case::empty(false)]
#[tokio::test]
async fn the_last_batch_of_a_scan_reads_the_view_to_its_end(#[case] has_documents: bool) {
    let mut running = Running::start(100, 50, 1_000_000).await;
    let sync = running.writer.access.mongod.clone();
    running.writer.scan_opened(&sync, READ_AFTER);
    running.writer.scan_exhausted();
    if has_documents {
        let changes = vec![Change::Upsert(doc! {"_id": 1, "text": "text 1"})];
        running.writer.apply(changes, Position::InitialSync(READ_AFTER, ScanPosition::Id(Bson::Int32(1)))).await.unwrap();
    }
    running.writer.scan_finished(&ScanPosition::Id(Bson::Int32(1))).await.unwrap();
    let finds = running.mongod.finds.lock().unwrap().clone();
    let to_the_end = doc! {"$expr": {"$gte": ["$_id", {"$literal": Bson::MinKey}]}};
    assert_eq!(finds.iter().map(|find| find.get_document("filter").unwrap().clone()).collect::<Vec<_>>(), [to_the_end]);
}

const READ_AFTER: bson::Timestamp = bson::Timestamp { time: 1, increment: 0 };
