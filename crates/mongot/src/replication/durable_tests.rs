//! Tests of the durable store.

use bson::doc;

use super::*;

fn open(path: &Path) -> (Durable, Vec<Document>) {
    let mut documents = Vec::new();
    let (durable, _) = Durable::open(path, "index".to_owned(), Engine::default(), |mut loaded| documents.append(&mut loaded)).unwrap();
    (durable, documents)
}

fn scratch(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("durable-{name}-{}", std::process::id()));
    drop(std::fs::remove_file(&path));
    path
}

fn upsert(document: Document) -> Write {
    Write::upsert(&document).unwrap()
}

#[test]
fn reopening_shows_only_what_was_committed() {
    let path = scratch("commit");
    let steady = Position::Steady("movies".into(), doc! {"_data": "82"});
    let (mut store, _) = open(&path);
    store.apply(&[upsert(doc! {"_id": 1}), upsert(doc! {"_id": 2})]).unwrap();
    store.apply(&[Write::delete(&Bson::Int32(2))]).unwrap();
    store.position = Some(steady.clone());
    store.commit().unwrap();
    store.apply(&[Write::delete(&Bson::Int32(1))]).unwrap();
    store.position = Some(Position::Dropped);
    drop(store);
    let (store, documents) = open(&path);
    assert_eq!((documents, store.committed), (vec![doc! {"_id": 1}], Some(steady)));
}

#[test]
fn reopening_keeps_the_order_in_which_documents_were_indexed() {
    let path = scratch("order");
    let (mut store, _) = open(&path);
    store.apply(&[upsert(doc! {"_id": 3}), upsert(doc! {"_id": 1}), upsert(doc! {"_id": 2})]).unwrap();
    store.commit().unwrap();
    drop(store);
    let (mut store, _) = open(&path);
    store.apply(&[upsert(doc! {"_id": 3, "new": {"$numberLong": "5"}})]).unwrap();
    store.commit().unwrap();
    drop(store);
    assert_eq!(open(&path).1, vec![doc! {"_id": 1}, doc! {"_id": 2}, doc! {"_id": 3, "new": {"$numberLong": "5"}}]);
}

#[test]
fn a_half_created_file_is_replaced() {
    let path = scratch("half");
    std::fs::write(path.with_extension("new"), [0; 4096]).unwrap();
    assert_eq!(open(&path).1, Vec::<Document>::new());
}

#[test]
fn clearing_keeps_only_the_new_position() {
    let path = scratch("clear");
    let (mut store, _) = open(&path);
    store.apply(&[upsert(doc! {"_id": 1})]).unwrap();
    store.commit().unwrap();
    store.clear(Some(Position::Dropped)).unwrap();
    drop(store);
    let (store, documents) = open(&path);
    assert_eq!((documents, store.committed), (vec![], Some(Position::Dropped)));
}

fn dynamic() -> Engine {
    Engine::new("i", &doc! {"mappings": {"dynamic": true}})
}

/// Commits two documents with the index they make, and reopens the store.
fn reopened_with_an_index(name: &str, spoil: impl FnOnce(&Path)) -> (Option<Engine>, Vec<Document>) {
    let path = scratch(name);
    drop(std::fs::remove_dir_all(path.with_extension("segments")));
    let (mut store, _) = open(&path);
    let mut index = dynamic();
    let documents = [doc! {"_id": 1, "text": "a"}, doc! {"_id": 2, "text": "b"}];
    documents.iter().for_each(|document| index.upsert(document));
    store.apply(&documents.iter().map(|document| upsert(document.clone())).collect::<Vec<_>>()).unwrap();
    store.index = Some(index);
    store.commit().unwrap();
    drop(store);
    spoil(&path.with_extension("segments"));
    let mut loaded = Vec::new();
    let (_, restored) = Durable::open(&path, "index".to_owned(), dynamic(), |mut documents| loaded.append(&mut documents)).unwrap();
    (restored, loaded)
}

#[test]
fn reopening_reads_the_saved_index_instead_of_the_documents_and_deletes_files_no_commit_names() {
    let directory = scratch("saved").with_extension("segments");
    let crashed = |directory: &Path| {
        ["0123.segment.tmp", "4567.vectors"].iter().for_each(|name| std::fs::write(directory.join(name), b"x").unwrap());
    };
    let (restored, loaded) = reopened_with_an_index("saved", crashed);
    assert_eq!((restored.map(|index| index.num_docs()), loaded), (Some(2), vec![]));
    let left: Vec<String> = std::fs::read_dir(directory).unwrap().map(|file| file.unwrap().file_name().into_string().unwrap()).collect();
    assert!(
        left.iter().any(|name| name.ends_with(".segment"))
            && !left.iter().any(|name| ["0123.segment.tmp", "4567.vectors"].contains(&name.as_str())),
        "{left:?}"
    );
}

#[test]
fn the_files_of_a_commit_are_synced_before_the_commit_names_them() {
    let directory = scratch("synced").with_extension("segments");
    drop(std::fs::remove_dir_all(&directory));
    let disk = Disk { memory: redb::backends::InMemoryBackend::new(), is_full: Arc::default() };
    let database = Database::builder().create_with_backend(disk).unwrap();
    let (files, mut index) = (Files::new(directory.clone()), dynamic());
    index.upsert(&doc! {"_id": 1, "text": "a"});
    let mut durable = Durable {
        identity: String::new(),
        database,
        uncommitted: None,
        position: None,
        committed: None,
        next_number: 0,
        files,
        index: Some(index),
    };
    crate::engine::SYNCED.with_borrow_mut(Vec::clear);
    durable.commit().unwrap();
    let synced = crate::engine::SYNCED.with_borrow(Clone::clone);
    let place = |path: &Path| synced.iter().position(|synced| synced == path).unwrap();
    let written: Vec<_> = std::fs::read_dir(&directory).unwrap().map(|file| file.unwrap().path()).collect();
    let committed = synced.iter().rposition(|synced| synced == Path::new("redb")).unwrap();
    assert!(!written.is_empty());
    assert!(written.iter().all(|file| place(file) < place(&directory)) && place(&directory) < committed, "{synced:?}");
}

/// Runs an ignored test of this module in a process of its own and gives what it printed.
fn printed_by(test: &str) -> String {
    let test = format!("replication::durable::tests::{test}");
    let run =
        std::process::Command::new(std::env::current_exe().unwrap()).args([&test, "--exact", "--ignored", "--nocapture"]).output().unwrap();
    String::from_utf8_lossy(&run.stdout).into_owned()
}

fn opened_with_damage(name: &str, damage: fn(&mut Vec<u8>)) {
    let spoil = |directory: &Path| {
        for file in std::fs::read_dir(directory).unwrap() {
            let path = file.unwrap().path();
            let mut bytes = std::fs::read(&path).unwrap();
            damage(&mut bytes);
            std::fs::write(path, bytes).unwrap();
        }
    };
    let (restored, loaded) = reopened_with_an_index(name, spoil);
    println!("restored {} loaded {}", restored.is_some(), loaded.len());
}

#[test]
#[ignore = "runs in a process of its own"]
fn opens_with_a_truncated_file() {
    opened_with_damage("truncated", |bytes| bytes.truncate(bytes.len() / 2));
}

#[test]
#[ignore = "runs in a process of its own"]
fn opens_with_a_bad_checksum() {
    opened_with_damage("checksum", |bytes| bytes[20] ^= 1);
}

#[rstest::rstest]
#[case("opens_with_a_truncated_file")]
#[case("opens_with_a_bad_checksum")]
fn a_damaged_saved_index_is_built_from_the_documents_with_one_warning(#[case] test: &str) {
    let printed = printed_by(test);
    assert!(printed.contains("restored false loaded 2"), "{printed}");
    let warnings: Vec<&str> = printed.lines().filter(|line| line.contains(r#""s":"WARN""#)).collect();
    assert!(warnings.len() == 1 && warnings.iter().all(|line| line.contains("The saved index cannot be read")), "{printed}");
}

/// A disk that can stop accepting writes.
#[derive(Debug)]
struct Disk {
    memory: redb::backends::InMemoryBackend,
    is_full: Arc<std::sync::atomic::AtomicBool>,
}

impl Disk {
    fn check(&self) -> std::result::Result<(), redb::BackendError> {
        let full = || redb::BackendError::Io(std::io::ErrorKind::StorageFull.into());
        if self.is_full.load(std::sync::atomic::Ordering::Relaxed) { Err(full()) } else { Ok(()) }
    }
}

impl redb::StorageBackend for Disk {
    fn len(&self) -> std::result::Result<u64, redb::BackendError> {
        self.memory.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> std::result::Result<(), redb::BackendError> {
        self.memory.read(offset, out)
    }
    fn set_len(&self, len: u64) -> std::result::Result<(), redb::BackendError> {
        self.check().and_then(|()| self.memory.set_len(len))
    }
    fn sync_data(&self) -> std::result::Result<(), redb::BackendError> {
        crate::engine::SYNCED.with_borrow_mut(|synced| synced.push("redb".into()));
        self.check().and_then(|()| self.memory.sync_data())
    }
    fn write(&self, offset: u64, data: &[u8]) -> std::result::Result<(), redb::BackendError> {
        self.check().and_then(|()| self.memory.write(offset, data))
    }
}

/// A store whose disk is full from now on.
fn store_on_a_full_disk() -> Store {
    let is_full = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let disk = Disk { memory: redb::backends::InMemoryBackend::new(), is_full: is_full.clone() };
    let database = Database::builder().set_cache_size(0).create_with_backend(disk).unwrap();
    let files = Files::new(std::env::temp_dir().join(format!("durable-full-{}", std::process::id())));
    let durable = Durable {
        identity: String::new(),
        database,
        uncommitted: None,
        position: None,
        committed: None,
        next_number: 0,
        files,
        index: None,
    };
    is_full.store(true, std::sync::atomic::Ordering::Relaxed);
    Store::start(|| Some(durable)).unwrap()
}

#[tokio::test]
#[ignore = "ends the process"]
async fn commits_to_a_full_disk() {
    store_on_a_full_disk().commit("Unexpected Exception: Failed to commit index").await.ok();
}

#[tokio::test]
#[ignore = "ends the process"]
async fn writes_to_a_full_disk() {
    let store = store_on_a_full_disk();
    for id in 0..1000 {
        store.apply(vec![upsert(doc! {"_id": id, "text": "x".repeat(10_000)})], Position::Dropped, None).await;
    }
    store.committed_position().await;
}

#[rstest::rstest]
#[case("commits_to_a_full_disk", "Unexpected Exception: Failed to commit index")]
#[case("writes_to_a_full_disk", "failed to write the index store")]
fn a_store_that_cannot_be_written_ends_the_process(#[case] test: &str, #[case] reason: &str) {
    crate::log::tests::assert_crashes(&format!("replication::durable::tests::{test}"), reason);
}

async fn documents_of(path: &Path, identity: &str) -> Result<Vec<Document>> {
    let loaded: Arc<std::sync::Mutex<Vec<Document>>> = Arc::default();
    let into = loaded.clone();
    Store::open(path, identity.to_owned(), Engine::default(), move |mut documents| into.lock().unwrap().append(&mut documents)).await?;
    Ok(Arc::into_inner(loaded).unwrap().into_inner().unwrap())
}

/// The bytes of a store with some documents, and the documents.
fn stored(path: &Path) -> (Vec<u8>, Vec<Document>) {
    let documents: Vec<Document> = (0..2000).map(|id| doc! {"_id": id, "text": format!("text {id}").repeat(20)}).collect();
    let (mut store, _) = open(path);
    store.apply(&documents.iter().cloned().map(upsert).collect::<Vec<_>>()).unwrap();
    store.commit().unwrap();
    drop(store);
    (std::fs::read(path).unwrap(), documents)
}

#[tokio::test]
async fn a_damaged_store_is_refused_or_read_right() {
    let path = scratch("damaged");
    let (bytes, documents) = stored(&path);
    let mut refused = 0;
    for place in (0..bytes.len()).step_by(bytes.len() / 60) {
        let mut damaged = bytes.clone();
        damaged[place..].iter_mut().take(16).for_each(|byte| *byte ^= 0x55);
        std::fs::write(&path, damaged).unwrap();
        match documents_of(&path, "index").await {
            Ok(read) => assert_eq!(read, documents, "damaged at {place}"),
            Err(_) => refused += 1,
        }
    }
    assert!(refused > 5, "{refused}");
}

#[tokio::test]
async fn documents_that_the_index_cannot_take_in_are_no_damage() {
    let path = scratch("unindexable");
    let (_, documents) = stored(&path);
    let error = Store::open(&path, "index".to_owned(), Engine::default(), |_| panic!("a bug")).await.err().unwrap();
    assert_eq!(error.downcast_ref::<Unindexable>().unwrap().to_string(), "the stored documents cannot be indexed: a bug");
    until_closed(&path).await;
    assert_eq!(documents_of(&path, "index").await.unwrap(), documents);
}

#[tokio::test]
async fn a_file_that_is_not_a_store_of_the_index_is_refused() {
    let path = scratch("foreign");
    let (bytes, documents) = stored(&path);
    assert_eq!(documents_of(&path, "index").await.unwrap(), documents);
    assert!(documents_of(&path, "another index").await.is_err());
    for other in [&b"not a store"[..], &[0; 100_000], bytes.get(..bytes.len() / 2).unwrap()] {
        std::fs::write(&path, other).unwrap();
        assert!(documents_of(&path, "index").await.is_err());
    }
}

#[tokio::test]
async fn a_store_of_an_older_layout_is_refused() {
    let path = scratch("layout");
    let database = Database::create(&path).unwrap();
    let transaction = database.begin_write().unwrap();
    transaction.open_table(TableDefinition::<&[u8], &[u8]>::new("documents")).unwrap().insert(&b"id"[..], &b"document"[..]).unwrap();
    transaction.commit().unwrap();
    drop(database);
    assert!(documents_of(&path, "index").await.is_err());
}
