//! Tests of the durable store.

use std::sync::Arc;

use bson::doc;

use super::*;

fn open(path: &Path) -> (Durable, Option<Engine>) {
    Durable::open(path, "index".to_owned(), dynamic()).unwrap()
}

fn scratch(name: &str) -> crate::scratch::Scratch {
    crate::scratch::Scratch::new(&format!("durable-{name}"))
}

/// The index of `documents`.
fn indexed(documents: &[Document]) -> Engine {
    let mut index = dynamic();
    documents.iter().for_each(|document| index.upsert(document));
    index
}

/// The `_id`s of the documents of `index`, which has nothing deleted, in the order of their numbers.
fn ids(index: &Engine) -> Vec<Bson> {
    (0..).map_while(|doc| index.id_of(doc)).collect()
}

#[test]
fn reopening_shows_only_what_was_committed() {
    let path = scratch("commit");
    let steady = Position::Steady("movies".into(), doc! {"_data": "82"});
    let (mut store, _) = open(&path);
    store.index = Some(indexed(&[doc! {"_id": 1}]));
    store.position = Some(steady.clone());
    store.commit().unwrap();
    store.index = Some(indexed(&[doc! {"_id": 1}, doc! {"_id": 2}]));
    store.position = Some(Position::Dropped);
    drop(store);
    let (store, restored) = open(&path);
    assert_eq!((ids(&restored.unwrap()), store.committed), (vec![Bson::Int32(1)], Some(steady)));
}

#[test]
fn a_half_created_file_is_replaced() {
    let path = scratch("half");
    std::fs::write(path.with_extension("new"), [0; 4096]).unwrap();
    assert!(open(&path).1.is_none());
}

#[test]
fn a_new_store_saves_an_empty_index_with_its_first_position() {
    let path = scratch("first");
    let (mut store, _) = open(&path);
    store.position = Some(Position::Dropped);
    store.commit().unwrap();
    drop(store);
    let (store, restored) = open(&path);
    assert_eq!((restored.map(|index| index.num_docs()), store.committed), (Some(0), Some(Position::Dropped)));
}

#[test]
fn clearing_keeps_only_the_new_position() {
    let path = scratch("clear");
    let (mut store, _) = open(&path);
    store.index = Some(indexed(&[doc! {"_id": 1}]));
    store.commit().unwrap();
    store.clear(Some(Position::Dropped)).unwrap();
    drop(store);
    let (store, restored) = open(&path);
    assert_eq!((restored.map(|index| index.num_docs()), store.committed), (Some(0), Some(Position::Dropped)));
}

fn dynamic() -> Engine {
    Engine::new("i", &doc! {"mappings": {"dynamic": true}})
}

/// Commits the index of two documents, spoils its files, and reopens the store.
fn reopened_with_an_index(path: &Path, spoil: impl FnOnce(&Path)) -> Result<Option<Engine>> {
    let (mut store, _) = open(path);
    store.index = Some(indexed(&[doc! {"_id": 1, "text": "a"}, doc! {"_id": 2, "text": "b"}]));
    store.position = Some(Position::Dropped);
    store.commit().unwrap();
    drop(store);
    spoil(&path.with_extension("segments"));
    Durable::open(path, "index".to_owned(), dynamic()).map(|(_, restored)| restored)
}

#[test]
fn reopening_reads_the_saved_index_and_deletes_files_no_commit_names() {
    let scratch = scratch("saved");
    let directory = scratch.with_extension("segments");
    let crashed = |directory: &Path| {
        ["0123.segment.tmp", "4567.vectors"].iter().for_each(|name| std::fs::write(directory.join(name), b"x").unwrap());
    };
    let restored = reopened_with_an_index(&scratch, crashed).unwrap();
    assert_eq!(restored.map(|index| index.num_docs()), Some(2));
    let left: Vec<String> = std::fs::read_dir(directory).unwrap().map(|file| file.unwrap().file_name().into_string().unwrap()).collect();
    assert!(
        left.iter().any(|name| name.ends_with(".segment"))
            && !left.iter().any(|name| ["0123.segment.tmp", "4567.vectors"].contains(&name.as_str())),
        "{left:?}"
    );
}

#[test]
fn the_files_of_a_commit_are_synced_before_the_commit_names_them() {
    let scratch = scratch("synced");
    let directory = scratch.with_extension("segments");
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
        files,
        index: Some(index),
        empty: dynamic(),
        on_saved: None,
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

/// A commit after a page of vectors could not be read keeps the position but not the saved
/// index, and fails, so that the restart refuses the store and the index is built again.
#[test]
fn a_commit_over_damaged_vectors_forgets_the_saved_index() {
    let path = scratch("damaged-vectors");
    let directory = path.with_extension("segments");
    drop(std::fs::remove_dir_all(&directory));
    let definition = doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": 8, "similarity": "euclidean"}]};
    let vectors = || {
        let schema = crate::engine::vector::Schema::from(
            &crate::definition::parse_stored(crate::definition::IndexKind::VectorSearch, &definition).unwrap(),
        );
        Engine::new("i", &definition).with_vectors(schema)
    };
    let documents: Vec<Document> =
        (0..600).map(|id: i32| doc! {"_id": id, "v": (0..8).map(|place| f64::from(id * 8 + place)).collect::<Vec<_>>()}).collect();
    let (mut store, _) = Durable::open(&path, "index".to_owned(), vectors()).unwrap();
    let mut index = vectors();
    let read = index.read(&documents.iter().collect::<Vec<_>>(), |_| ());
    read.into_iter().for_each(|(analyzed, _)| index.append(analyzed));
    store.index = Some(index.snapshot());
    store.commit().unwrap();
    index.vectors.offload(&store.files.disk());

    // The first page of the chunk starts where its payload ends, which its trailer names.
    let chunk = std::fs::read_dir(&directory)
        .unwrap()
        .map(|file| file.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "chunk"))
        .unwrap();
    let mut bytes = std::fs::read(&chunk).unwrap();
    let trailer = bytes.len() - 12;
    let payload_end = u64::from_le_bytes(bytes[trailer..trailer + 8].try_into().unwrap());
    bytes[usize::try_from(payload_end).unwrap() + 1] ^= 1;
    std::fs::write(&chunk, bytes).unwrap();
    let query = crate::engine::vector::Vector::Float(vec![0.0; 8]);
    let search = crate::engine::vector::Search { field: 0, vector: &query, candidates: None, limit: 5, filter: None, average: false };
    assert!(index.nearest(&search).iter().all(|(_, doc)| index.id_of(*doc).as_ref().and_then(Bson::as_i32).is_some_and(|id| id >= 128)));

    store.position = Some(Position::Steady("movies".into(), doc! {"_data": "83"}));
    store.index = Some(index);
    let error = store.commit().unwrap_err();
    assert!(format!("{error:#}").contains("damaged"), "{error:#}");
    drop(store);
    let refused = Durable::open(&path, "index".to_owned(), vectors()).err().unwrap();
    assert_eq!(refused.to_string(), "the store names no saved index");
}

#[rstest::rstest]
#[case::truncated(|bytes: &mut Vec<u8>| bytes.truncate(bytes.len() / 2))]
#[case::checksum(|bytes: &mut Vec<u8>| bytes[20] ^= 1)]
fn a_saved_index_that_cannot_be_read_is_refused(#[case] damage: fn(&mut Vec<u8>)) {
    let spoil = |directory: &Path| {
        for file in std::fs::read_dir(directory).unwrap() {
            let path = file.unwrap().path();
            let mut bytes = std::fs::read(&path).unwrap();
            damage(&mut bytes);
            std::fs::write(path, bytes).unwrap();
        }
    };
    assert!(reopened_with_an_index(&scratch("spoiled"), spoil).is_err());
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
        files,
        index: None,
        empty: Engine::default(),
        on_saved: None,
    };
    is_full.store(true, std::sync::atomic::Ordering::Relaxed);
    Store::start(watch::Sender::new(()).subscribe(), || Some(durable)).unwrap()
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
        store.apply(Position::Dropped, Some(indexed(&[doc! {"_id": id, "text": "x".repeat(10_000)}])));
        store.commit("failed to write the index store");
    }
    store.committed_position().await;
}

#[rstest::rstest]
#[case("commits_to_a_full_disk", "Unexpected Exception: Failed to commit index")]
#[case("writes_to_a_full_disk", "failed to write the index store")]
fn a_store_that_cannot_be_written_ends_the_process(#[case] test: &str, #[case] reason: &str) {
    crate::log::tests::assert_crashes(&format!("replication::durable::tests::{test}"), reason);
}

async fn ids_of(path: &Path, identity: &str) -> Result<Vec<Bson>> {
    let (_, restored) = Store::open(path, identity.to_owned(), dynamic(), &watch::Sender::new(())).await?;
    Ok(restored.as_ref().map(ids).unwrap_or_default())
}

/// The bytes of a store with the index of some documents, and their `_id`s.
fn stored(path: &Path) -> (Vec<u8>, Vec<Bson>) {
    let documents: Vec<Document> = (0..2000).map(|id| doc! {"_id": id, "text": format!("text {id}").repeat(20)}).collect();
    let (mut store, _) = open(path);
    store.index = Some(indexed(&documents));
    store.position = Some(Position::Dropped);
    store.commit().unwrap();
    drop(store);
    (std::fs::read(path).unwrap(), (0..2000).map(Bson::Int32).collect())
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
        match ids_of(&path, "index").await {
            Ok(read) => assert_eq!(read, documents, "damaged at {place}"),
            Err(_) => refused += 1,
        }
    }
    assert!(refused > 5, "{refused}");
}

#[tokio::test]
async fn a_file_that_is_not_a_store_of_the_index_is_refused() {
    let path = scratch("foreign");
    let (bytes, documents) = stored(&path);
    assert_eq!(ids_of(&path, "index").await.unwrap(), documents);
    assert!(ids_of(&path, "another index").await.is_err());
    for other in [&b"not a store"[..], &[0; 100_000], bytes.get(..bytes.len() / 2).unwrap()] {
        std::fs::write(&path, other).unwrap();
        assert!(ids_of(&path, "index").await.is_err());
    }
}

#[tokio::test]
async fn a_store_of_an_older_layout_is_refused() {
    let path = scratch("layout");
    let database = Database::create(&path).unwrap();
    let transaction = database.begin_write().unwrap();
    transaction.open_table(TableDefinition::<u64, &[u8]>::new("documents")).unwrap().insert(0, &b"document"[..]).unwrap();
    transaction.commit().unwrap();
    drop(database);
    assert!(ids_of(&path, "index").await.is_err());
}

/// A shutdown waits for a commit that is still being written, as the reference does.
#[tokio::test]
async fn a_store_is_closed_only_after_its_last_commit() {
    let path = scratch("closed");
    let threads = watch::Sender::new(());
    let (store, _) = Store::open(&path, "index".to_owned(), dynamic(), &threads).await.unwrap();
    let documents: Vec<Document> = (0..2000).map(|id| doc! {"_id": id, "text": format!("word{id} ").repeat(50)}).collect();
    store.apply(Position::Dropped, Some(indexed(&documents)));
    drop(store.commit("failed to commit index"));
    drop(store);
    threads.closed().await;
    let restored = redb::ReadOnlyDatabase::open(&*path).map(drop);
    assert!(restored.is_ok(), "{restored:?}");
    let (_, restored) = open(&path);
    assert_eq!(restored.map(|index| index.num_docs()), Some(2000));
}
