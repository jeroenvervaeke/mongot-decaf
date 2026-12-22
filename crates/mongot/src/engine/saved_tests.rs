//! Tests of the index in files.

use std::sync::RwLock;

use bson::{Document, doc};

use super::super::window;
use super::*;
use crate::definition::{IndexKind, parse_stored};
use crate::engine::vector::Schema;
use crate::scratch::Scratch;

fn directory(name: &str) -> Scratch {
    Scratch::new(&format!("saved-{name}"))
}

fn texts() -> Document {
    doc! {"mappings": {"dynamic": true, "fields": {"place": {"type": "geo", "indexShapes": true}}}}
}

/// Documents with every kind of value, and enough text that the sources go to a file.
fn documents(count: i32) -> Vec<Document> {
    let square = bson::bson!({"type": "Polygon", "coordinates": [[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0], [0.0, 0.0]]]});
    let document = |id: i32| {
        let text = format!("word{} common {}", id % 7, "filler ".repeat(600));
        doc! {"_id": id, "text": text, "number": id, "when": bson::DateTime::from_millis(i64::from(id)), "tags": ["a", "b"], "place": square.clone(), "nested": {"inner": id % 3}}
    };
    (0..count).map(document).collect()
}

fn add(engine: &mut Engine, documents: &[Document]) {
    let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
    read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
}

fn encoded(engine: &Engine) -> Vec<Vec<u8>> {
    let segments =
        engine.parts.iter().map(|part| postcard::to_stdvec(&(&*part.segment, part.segment.sources.starts(), &*part.deleted)).unwrap());
    segments.chain([postcard::to_stdvec(&engine.vectors).unwrap()]).collect()
}

fn sources(engine: &Engine) -> Vec<Option<Vec<u8>>> {
    engine.parts.iter().flat_map(|part| (0..part.segment.len()).map(|doc| part.segment.sources.bytes(window::narrow(doc)))).collect()
}

fn text_engine() -> Engine {
    let mut engine = Engine::new("i", &texts());
    add(&mut engine, &documents(700));
    engine.delete(&bson::Bson::Int32(3));
    engine
}

/// An index of vectors with a graph, and an empty one of the same definition.
fn vector_engine() -> (Engine, Engine) {
    let definition = doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": 8, "similarity": "cosine", "quantization": "scalar"}, {"type": "filter", "path": "f"}]};
    let schema = || Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
    let mut engine = Engine::new("i", &definition).with_vectors(schema());
    add(&mut engine, &vector_documents(0..1200));
    engine.delete(&bson::Bson::Int32(5));
    let engine = RwLock::new(engine);
    super::super::compact(&engine);
    (engine.into_inner().unwrap(), Engine::new("i", &definition).with_vectors(schema()))
}

fn vector_documents(ids: std::ops::Range<i32>) -> Vec<Document> {
    let vector = |id: i32| (0..8).map(|place| f64::from((id * 31 + place * 17) % 23) - 11.0).collect::<Vec<_>>();
    ids.map(|id| doc! {"_id": id, "v": vector(id), "f": id % 2}).collect()
}

/// Where the chunks of each place of vectors end, of the places that have rows.
fn chunk_ends(saved: &Saved) -> Vec<Vec<usize>> {
    saved.chunks.iter().map(|(_, files)| files.iter().map(|(_, end)| *end).collect::<Vec<_>>()).filter(|ends| !ends.is_empty()).collect()
}

fn chunk_files(saved: &Saved) -> Vec<String> {
    saved.chunks.iter().flat_map(|(_, files)| files.iter().map(|(file, _)| file.clone())).collect()
}

#[test]
fn a_saved_index_reads_back_the_same() {
    let path = directory("same");
    let engine = text_engine();
    let mut files = Files::new(path.to_path_buf());
    let saved = files.save(&engine).unwrap();
    let restored =
        Files::new(path.to_path_buf()).restore(&Saved::decode(&saved.encode().unwrap()).unwrap(), Engine::new("i", &texts())).unwrap();
    let (restored_parts, parts) = (encoded(&restored), encoded(&engine));
    assert_eq!(restored_parts.len(), parts.len());
    for (place, (restored, part)) in restored_parts.iter().zip(&parts).enumerate() {
        let differs = restored.iter().zip(part).position(|(a, b)| a != b);
        assert!(restored == part, "part {place} of {} differs from byte {differs:?} on", parts.len());
    }
    assert_eq!(sources(&restored), sources(&engine));
    assert!(engine.parts.iter().any(|part| part.segment.sources.starts().last() > Some(&(1 << 20))));
    assert_eq!((restored.num_docs(), restored.next_serial), (699, engine.next_serial));
}

#[test]
fn saved_vectors_read_back_the_same() {
    let path = directory("vectors");
    let (engine, empty) = vector_engine();
    let saved = Files::new(path.to_path_buf()).save(&engine).unwrap();
    let restored = Files::new(path.to_path_buf()).restore(&saved, empty).unwrap();
    assert_eq!(encoded(&restored), encoded(&engine));
    assert_eq!(restored.vectors.schema.fields.len(), 1);
}

#[test]
fn saved_vectors_leave_memory_and_search_the_same() {
    let path = directory("offload");
    let (mut engine, _) = vector_engine();
    add(&mut engine, &vector_documents(1200..3000));
    let before = encoded(&engine);
    let mut files = Files::new(path.to_path_buf());
    files.save(&engine).unwrap();
    let in_memory = engine.vectors.vectors_in_memory();
    engine.vectors.offload(&files.disk());
    assert_eq!(engine.vectors.vectors_in_memory(), (3000 % 512) * 8 * 4, "of {in_memory}");
    assert_eq!(encoded(&engine), before);
}

/// A page of vectors that cannot be read is never served as a vector, and a later save fails, so
/// that the index is built again.
#[test]
fn a_damaged_page_of_vectors_is_never_a_hit_and_cannot_be_saved_again() {
    let path = directory("damaged-vectors");
    let (mut engine, _) = vector_engine();
    let mut files = Files::new(path.to_path_buf());
    let saved = files.save(&engine).unwrap();
    engine.vectors.offload(&files.disk());
    // The first page, of the rows of the documents 0 to 127, starts where the payload ends, which the
    // trailer names. Its rows are in a whole block, which is read from the file.
    let file = path.join(&chunk_files(&saved)[0]);
    let mut bytes = std::fs::read(&file).unwrap();
    let trailer = bytes.len() - 12;
    let payload_end = u64::from_le_bytes(bytes[trailer..trailer + 8].try_into().unwrap());
    bytes[usize::try_from(payload_end).unwrap() + 1] ^= 1;
    std::fs::write(&file, bytes).unwrap();
    assert!(!files.is_damaged(None));

    let lost = |engine: &Engine, hits: &[crate::engine::vector::Hit]| {
        hits.iter().filter(|(_, doc)| engine.id_of(*doc).and_then(bson::Bson::as_i32).is_some_and(|id| id < 128)).count()
    };
    for id in [3, 50, 100, 127, 1180] {
        let vector = crate::engine::vector::Vector::Float(
            vector_documents(id..id + 1)[0].get_array("v").unwrap().iter().map(|v| v.as_f64().unwrap() as f32).collect(),
        );
        for candidates in [None, Some(100)] {
            let search = crate::engine::vector::Search { field: 0, vector: &vector, candidates, limit: 50, filter: None, average: false };
            let hits = engine.nearest(&search);
            assert!(!hits.is_empty());
            assert_eq!(lost(&engine, &hits), 0, "{id} {candidates:?}: {hits:?}");
        }
    }
    assert!(files.is_damaged(None));

    // A copy without a deleted document copies the lost rows as lost ones.
    engine.delete(&bson::Bson::Int32(7));
    let engine = RwLock::new(engine);
    super::super::compact(&engine);
    let engine = engine.into_inner().unwrap();
    let (copy, other) = (directory("damaged-vectors-copy"), directory("other"));
    let error = Files::new(copy.to_path_buf()).save(&engine).unwrap_err();
    assert!(files.is_damaged(Some(&error)) && Files::new(other.to_path_buf()).is_damaged(Some(&error)), "{error:#}");
}

#[test]
fn a_commit_writes_only_the_new_vectors_until_a_copy_without_the_deleted_ones_starts_anew() {
    let path = directory("chunks");
    let (mut engine, empty) = vector_engine();
    let mut files = Files::new(path.to_path_buf());
    let first = files.save(&engine).unwrap();
    assert_eq!(chunk_ends(&first), [[1200]]);

    add(&mut engine, &vector_documents(1200..1300));
    let second = files.save(&engine).unwrap();
    assert_eq!(chunk_ends(&second), [[1200, 1300]]);
    assert!(chunk_files(&first).iter().all(|file| chunk_files(&second).contains(file)));
    let size = |files: Vec<String>| files.iter().map(|file| std::fs::metadata(path.join(file)).unwrap().len()).collect::<Vec<_>>();
    let sizes = size(chunk_files(&second));
    assert!(sizes[1] * 8 < sizes[0], "{sizes:?}");

    // A chunk takes the place of the chunks before it that are no larger.
    add(&mut engine, &vector_documents(1300..1400));
    let third = files.save(&engine).unwrap();
    assert_eq!(chunk_ends(&third), [[1200, 1400]]);
    files.sweep(Some(&third));
    let restored = Files::new(path.to_path_buf()).restore(&third, empty).unwrap();
    assert_eq!(encoded(&restored), encoded(&engine));

    (0..1100).for_each(|id| engine.delete(&bson::Bson::Int32(id)));
    let engine = RwLock::new(engine);
    super::super::compact(&engine);
    let engine = engine.into_inner().unwrap();
    let fourth = files.save(&engine).unwrap();
    assert_eq!(chunk_ends(&fourth), [[300]]);
    assert!(chunk_files(&third).iter().all(|file| !chunk_files(&fourth).contains(file)));
    let restored = Files::new(path.to_path_buf()).restore(&fourth, vector_engine().1).unwrap();
    assert_eq!(encoded(&restored), encoded(&engine));
}

#[test]
fn a_segment_is_written_once_and_merged_ones_are_swept() {
    let path = directory("once");
    let mut engine = Engine::new("i", &texts());
    let mut files = Files::new(path.to_path_buf());
    add(&mut engine, &documents(10));
    let first = files.save(&engine).unwrap();
    add(&mut engine, &documents(5));
    let second = files.save(&engine).unwrap();
    assert_eq!(second.parts.first().map(|part| &part.file), first.parts.first().map(|part| &part.file));
    std::fs::write(path.join("left-by-a-crash.segment.tmp"), b"x").unwrap();
    files.sweep(Some(&second));
    let mut left: Vec<String> = std::fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    left.sort();
    let mut named: Vec<String> =
        second.parts.iter().map(|part| part.file.clone()).chain(second.vectors.clone()).chain(chunk_files(&second)).collect();
    named.sort();
    assert_eq!(left, named);
}

#[rstest::rstest]
#[case::damaged(|bytes: &mut Vec<u8>| bytes[40] ^= 1, "checksum")]
#[case::cut_short(|bytes: &mut Vec<u8>| bytes.truncate(bytes.len() / 2), "checksum")]
#[case::empty(|bytes: &mut Vec<u8>| bytes.clear(), "cut short")]
#[case::other_format(|bytes: &mut Vec<u8>| other_format(bytes), "format")]
fn a_bad_file_is_not_read(#[case] spoil: fn(&mut Vec<u8>), #[case] reason: &str) {
    let path = directory(reason.replace(' ', "-").as_str());
    let mut engine = Engine::new("i", &texts());
    add(&mut engine, &documents(3));
    let saved = Files::new(path.to_path_buf()).save(&engine).unwrap();
    let file = path.join(&saved.parts[0].file);
    let mut bytes = std::fs::read(&file).unwrap();
    spoil(&mut bytes);
    std::fs::write(&file, bytes).unwrap();
    let error = Files::new(path.to_path_buf()).restore(&saved, Engine::new("i", &texts())).unwrap_err();
    assert!(format!("{error:#}").contains(reason), "{error:#}");
}

#[test]
fn a_damaged_block_of_sources_loses_only_its_documents() {
    let path = directory("block");
    let mut engine = Engine::new("i", &texts());
    add(&mut engine, &documents(100));
    let saved = Files::new(path.to_path_buf()).save(&engine).unwrap();
    let file = path.join(&saved.parts[0].file);
    let mut bytes = std::fs::read(&file).unwrap();
    // The sources are the last 430 kB, before the trailer.
    let middle = bytes.len() - 200_000;
    bytes[middle] ^= 1;
    std::fs::write(&file, bytes).unwrap();
    let restored = Files::new(path.to_path_buf()).restore(&saved, Engine::new("i", &texts())).unwrap();
    let (before, after) = (sources(&engine), sources(&restored));
    let lost = after.iter().filter(|source| source.is_none()).count();
    assert!((1..=20).contains(&lost), "{lost} documents lost");
    assert!(before.iter().zip(&after).all(|(own, read)| read.is_none() || own == read));
}

/// A whole file of another format, with a checksum that matches.
fn other_format(bytes: &mut [u8]) {
    bytes[8] = 9;
    let body = bytes.len() - 4;
    let payload_end = usize::try_from(u64::from_le_bytes(bytes[body - 8..body].try_into().unwrap())).unwrap();
    let sum = crc32fast::hash(&bytes[..payload_end]);
    bytes[body..].copy_from_slice(&sum.to_le_bytes());
}

/// Bytes that commits write for 100,000 vectors with 100 updates a second and a commit a minute,
/// against a rewrite of all vectors. `cargo test --release bytes_written_per_commit -- --ignored --nocapture`
#[test]
#[ignore = "a measurement that takes minutes"]
fn bytes_written_per_commit() {
    let dimensions: i32 = std::env::var("DIMENSIONS").ok().and_then(|value| value.parse().ok()).unwrap_or(768);
    let definition = doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": dimensions, "similarity": "cosine"}]};
    let schema = Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
    let vector = || (0..dimensions).map(|_| rand::random::<f64>() - 0.5).collect::<Vec<_>>();
    let documents = |ids: std::ops::Range<i32>| ids.map(|id| doc! {"_id": id, "v": vector()}).collect::<Vec<_>>();
    let engine = RwLock::new(Engine::new("i", &definition).with_vectors(schema));
    for start in (0..100_000).step_by(10_000) {
        add(&mut engine.write().unwrap(), &documents(start..start + 10_000));
    }
    super::super::compact(&engine);
    let path = directory("per-commit");
    let mut files = Files::new(path.to_path_buf());
    let mut written: std::collections::HashSet<String> = std::collections::HashSet::new();
    for commit in 0..=20 {
        if commit > 0 {
            let first = (commit * 6_000) % 94_000;
            let ids = first..first + 6_000;
            ids.clone().for_each(|id| engine.write().unwrap().delete(&bson::Bson::Int32(id)));
            add(&mut engine.write().unwrap(), &documents(ids));
            super::super::compact(&engine);
        }
        let engine = engine.read().unwrap();
        let saved = files.save(&engine).unwrap();
        files.sweep(Some(&saved));
        let new: Vec<String> = std::fs::read_dir(&path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| !written.contains(name))
            .collect();
        let bytes: u64 = new.iter().map(|name| std::fs::metadata(path.join(name)).unwrap().len()).sum();
        written.extend(new);
        let all_vectors = postcard::to_stdvec(&engine.vectors).unwrap().len();
        println!("commit {commit}: written {bytes} bytes, a rewrite of all vectors {all_vectors} bytes");
    }
}

#[test]
fn the_stored_source_of_vectors_is_kept_through_merges_and_restores() {
    let definition = doc! {
        "fields": [{"type": "vector", "path": "v", "numDimensions": 8, "similarity": "cosine"}, {"type": "filter", "path": "f"}],
        "storedSource": {"include": ["f", "n"]},
    };
    let schema = || Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
    let mut documents = vector_documents(0..1500);
    // Read back as it is, not as the number that serde makes of it.
    documents.iter_mut().for_each(|document| drop(document.insert("n", doc! {"$numberLong": "5"})));
    let engine = RwLock::new(Engine::new("i", &definition).with_vectors(schema()));
    documents.chunks(300).for_each(|chunk| add(&mut engine.write().unwrap(), chunk));
    super::super::compact(&engine);
    let engine = engine.into_inner().unwrap();
    assert!(engine.parts.len() < 5, "merged into {} parts", engine.parts.len());
    let expected: Vec<Option<Document>> = documents.iter().map(|document| schema().stored(document)).collect();
    assert!(expected.iter().all(|stored| stored.as_ref().is_some_and(|stored| stored.contains_key("n"))));
    let stored = |engine: &Engine| (0..1500).map(|id| engine.stored(engine.doc_of(&bson::Bson::Int32(id))?)).collect::<Vec<_>>();
    assert_eq!(stored(&engine), expected);
    let path = directory("stored-vectors");
    let saved = Files::new(path.to_path_buf()).save(&engine).unwrap();
    let restored = Files::new(path.to_path_buf()).restore(&saved, Engine::new("i", &definition).with_vectors(schema())).unwrap();
    assert_eq!(stored(&restored), expected);
}

/// vectorSearch latency over 100,000 vectors of 768, in memory and read from their files through a
/// warm cache, with the pages read per query. `cargo test --release vector_query_latency -- --ignored --nocapture`
#[test]
#[ignore = "a measurement that takes minutes"]
fn vector_query_latency() {
    let definition = doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": 768, "similarity": "cosine"}]};
    let schema = Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
    // Near one of 1,000 centers, as embeddings of related texts are.
    let centers: Vec<Vec<f64>> = (0..1000).map(|_| (0..768).map(|_| rand::random::<f64>() - 0.5).collect()).collect();
    let point = || centers[rand::random_range(0..1000)].iter().map(|value| value + (rand::random::<f64>() - 0.5) * 0.3).collect::<Vec<_>>();
    let documents = |ids: std::ops::Range<i32>| ids.map(|id| doc! {"_id": id, "v": point()}).collect::<Vec<_>>();
    let engine = RwLock::new(Engine::new("i", &definition).with_vectors(schema));
    for start in (0..100_000).step_by(10_000) {
        add(&mut engine.write().unwrap(), &documents(start..start + 10_000));
        super::super::compact(&engine);
    }
    let mut engine = engine.into_inner().unwrap();
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "test vectors")]
    let queries: Vec<crate::engine::vector::Vector> =
        (0..2000).map(|_| crate::engine::vector::Vector::Float(point().iter().map(|value| *value as f32).collect())).collect();
    // As the benchmark does: 2,000 queries, then the first 1,000 of them again.
    let run = |engine: &Engine, label: &str| {
        let loads = crate::engine::pages::LOADS.load(std::sync::atomic::Ordering::Relaxed);
        let mut times: Vec<(std::time::Duration, usize)> = queries
            .iter()
            .take(if label.contains("first") { 2000 } else { 1000 })
            .enumerate()
            .map(|(number, query)| {
                let search = crate::engine::vector::Search {
                    field: 0,
                    vector: query,
                    candidates: Some(100),
                    limit: 10,
                    filter: None,
                    average: false,
                };
                let started = std::time::Instant::now();
                assert!(!engine.nearest(&search).is_empty());
                (started.elapsed(), number)
            })
            .collect();
        times.sort();
        let loads = crate::engine::pages::LOADS.load(std::sync::atomic::Ordering::Relaxed) - loads;
        let slowest: Vec<usize> = times.iter().rev().take(5).map(|(_, number)| *number).collect();
        println!(
            "{label}: p50 {:?} p99 {:?} max {:?}, {loads} pages read, slowest {slowest:?}",
            times[times.len() / 2].0,
            times[times.len() * 99 / 100].0,
            times[times.len() - 1].0
        );
    };
    run(&engine, "in memory, first");
    run(&engine, "in memory, again");
    let latency = directory("latency");
    let mut files = Files::new(latency.to_path_buf());
    files.save(&engine).unwrap();
    engine.vectors.offload(&files.disk());
    run(&engine, "from files, first");
    run(&engine, "from files, again");
    run(&engine, "from files, third");
}

#[derive(Serialize, Deserialize)]
struct Ids(#[serde(with = "values")] Vec<Option<Bson>>);

/// The `_id`s come back as they were, whatever their type, and as the decoding through a whole
/// document that the files were written for gives them.
#[test]
fn ids_of_every_type_are_read_back_unchanged() {
    use bson::spec::BinarySubtype;
    let ids = vec![
        Some(Bson::Int32(-7)),
        None,
        Some(Bson::Int64(i64::MAX)),
        Some(Bson::Double(-0.0)),
        Some(Bson::Double(f64::NAN)),
        Some(Bson::String("$café".into())),
        Some(Bson::ObjectId(bson::oid::ObjectId::from_bytes([7; 12]))),
        Some(Bson::DateTime(bson::DateTime::from_millis(-1))),
        Some(Bson::Timestamp(bson::Timestamp { time: 1, increment: 2 })),
        Some(Bson::Binary(bson::Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 255] })),
        Some(Bson::Binary(bson::Binary { subtype: BinarySubtype::Uuid, bytes: vec![1; 16] })),
        Some(Bson::Binary(bson::Binary { subtype: BinarySubtype::BinaryOld, bytes: vec![2, 3] })),
        Some(Bson::Decimal128(bson::Decimal128::from_bytes([9; 16]))),
        Some(Bson::Document(doc! {"b": 1, "a": [1, "x", {"c": null}]})),
        Some(Bson::Array(vec![Bson::Null, Bson::Boolean(true)])),
        Some(Bson::Null),
        Some(Bson::MinKey),
        Some(Bson::MaxKey),
        Some(Bson::Symbol("s".into())),
        Some(Bson::RegularExpression(bson::Regex { pattern: "a.c".try_into().unwrap(), options: "ix".try_into().unwrap() })),
        Some(Bson::JavaScriptCode("f()".into())),
    ];
    let bytes = postcard::to_stdvec(&Ids(ids.clone())).unwrap();
    let Ids(read) = postcard::from_bytes(&bytes).unwrap();
    let through_documents = |bytes: Vec<u8>| bson::deserialize_from_slice::<Document>(&bytes).unwrap().get("").cloned();
    let encoded: Vec<Option<Vec<u8>>> = postcard::from_bytes(&bytes).unwrap();
    let expected: Vec<Option<Bson>> = encoded.into_iter().map(|bytes| bytes.and_then(through_documents)).collect();
    assert_eq!(format!("{read:?}"), format!("{expected:?}"));
    assert_eq!(format!("{read:?}"), format!("{ids:?}"));
}
