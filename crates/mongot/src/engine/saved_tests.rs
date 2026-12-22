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

/// A whole file of another format, with a checksum that matches.
fn other_format(bytes: &mut [u8]) {
    bytes[8] = 9;
    let body = bytes.len() - 4;
    let sum = crc32fast::hash(&bytes[..body - 8]);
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
