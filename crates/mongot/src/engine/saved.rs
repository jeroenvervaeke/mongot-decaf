//! The index in files next to its store, so that a restart reads the segments back instead of
//! analyzing every document again, as Lucene opens the segments of its last commit.
//!
//! A segment never changes, so each one is written once, to a file of its own. The values of new
//! vectors are written once, to chunks; their graphs and deletions change in place, so those are
//! written again, to a new file, when the vectors changed (`vector::saved`). A file is only named by a
//! commit once it is whole on disk: it is written under a temporary name, synced and renamed. It
//! starts with its format and ends with a checksum of everything before it, so a file that is cut
//! short, damaged or of another format is not used.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use bson::Bson;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::segment::Part;
use super::sources::Sources;
use super::vector::{Place, Serial, VectorIndex};
use super::window::bit_set;
use super::{DocId, Engine, Segment};

/// The version of the files. A file of another one is not read, and the index is built again.
const FORMAT: u32 = 2;
/// The magic number and the format.
const HEADER: u64 = 12;
/// Where the payload ends, and the checksum.
const TRAILER: u64 = 12;
const CHUNK: usize = 1 << 20;

mod chunks;

/// What a commit stores about the index in files, with the position it belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    parts: Vec<SavedPart>,
    next_serial: Serial,
    /// The vectors without the values of their rows, and the chunks of those values.
    vectors: Option<String>,
    chunks: Vec<(Place, Vec<(String, usize)>)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SavedPart {
    file: String,
    base: DocId,
    /// The deleted root documents, as a bit set.
    deleted: Vec<u64>,
    deletions: usize,
}

/// The files of the index of one store, and which of them hold what this process has.
#[derive(Debug)]
pub struct Files {
    directory: PathBuf,
    /// The file of each segment by its key.
    segments: HashMap<u64, String>,
    /// The file of the vectors, with the version they had.
    vectors: Option<(u64, String)>,
    /// The chunks of the values of the rows of each place.
    chains: HashMap<Place, chunks::Chain>,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Segment,
    Vectors,
    Chunk,
}

impl Saved {
    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(postcard::to_stdvec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }

    /// How many segments there are.
    pub fn segments(&self) -> usize {
        self.parts.len()
    }
}

impl Files {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory, segments: HashMap::new(), vectors: None, chains: HashMap::new() }
    }

    /// Writes what is not in a file yet of `engine`, and gives what a commit stores about it.
    pub fn save(&mut self, engine: &Engine) -> Result<Saved> {
        std::fs::create_dir_all(&self.directory)?;
        let mut parts = Vec::with_capacity(engine.parts.len());
        let mut written = false;
        for part in &engine.parts {
            let file = match self.segments.get(&part.key) {
                Some(file) => file.clone(),
                None => {
                    let segment = &part.segment;
                    let (file, _) = write(&self.directory, Kind::Segment, &(&**segment, segment.sources.starts()), |out| {
                        segment.sources.write_to(out)
                    })?;
                    self.segments.insert(part.key, file.clone());
                    written = true;
                    file
                }
            };
            parts.push(SavedPart { file, base: part.base, deleted: part.deleted.to_vec(), deletions: part.deletions });
        }
        let vectors = &engine.vectors;
        let vectors = match &self.vectors {
            Some((version, file)) if *version == vectors.version() => Some(file.clone()),
            _ => {
                let mut writer = chunks::Writer { files: self, places: Vec::new() };
                vectors.save_values(&mut writer)?;
                let places = writer.places;
                self.chains.retain(|place, _| places.contains(place));
                let (file, _) = write(&self.directory, Kind::Vectors, &vectors.skeleton(), |_| Ok(()))?;
                self.vectors = Some((vectors.version(), file.clone()));
                written = true;
                Some(file)
            }
        };
        if written {
            sync(&File::open(&self.directory)?, &self.directory)?;
        }
        let chunks = self
            .chains
            .iter()
            .map(|(place, chain)| (*place, chain.files.iter().map(|link| (link.name.clone(), link.end)).collect()))
            .collect();
        Ok(Saved { parts, next_serial: engine.next_serial, vectors, chunks })
    }

    /// The index that `saved` describes. `empty` gives what is not in the files: the name, the
    /// definition and the schema of the vectors.
    pub fn restore(&mut self, saved: &Saved, empty: Engine) -> Result<Engine> {
        let segment_of = |saved: &SavedPart| self.read_segment(&saved.file).with_context(|| format!("segment {}", saved.file));
        let segments: Vec<Segment> = saved.parts.par_iter().map(segment_of).collect::<Result<_>>()?;
        let mut parts = Vec::with_capacity(saved.parts.len());
        for (saved, segment) in saved.parts.iter().zip(segments) {
            ensure!(saved.deleted.len() == bit_set(segment.len()).len(), "the deletions of {} do not fit its documents", saved.file);
            let mut part = Part::new(segment);
            (part.base, part.deleted, part.deletions) = (saved.base, Arc::new(saved.deleted.clone()), saved.deletions);
            self.segments.insert(part.key, saved.file.clone());
            parts.push(part);
        }
        let vectors = match &saved.vectors {
            Some(file) => {
                let mut vectors: VectorIndex =
                    read(&self.directory.join(file), Kind::Vectors).with_context(|| format!("vectors {file}"))?;
                let mut reader = chunks::Reader { files: self, named: &saved.chunks };
                vectors.load_values(&empty.vectors.schema, &mut reader).with_context(|| format!("the chunks of {file}"))?;
                self.vectors = Some((vectors.version(), file.clone()));
                vectors
            }
            None => empty.vectors.clone(),
        };
        Ok(Engine { parts, vectors, next_serial: saved.next_serial, ..empty })
    }

    /// Where the vectors of the last save are in files.
    pub fn disk(&self) -> super::vector::Disk {
        chunks::disk(self)
    }

    /// Whether the files hold vectors that could not be read, or `error` is of such vectors.
    pub fn is_damaged(&self, error: Option<&anyhow::Error>) -> bool {
        let of_damage = |error: &anyhow::Error| {
            error.chain().any(|cause| {
                let inner = cause.downcast_ref::<io::Error>().and_then(io::Error::get_ref);
                cause.is::<super::vector::Damaged>() || inner.is_some_and(|inner| inner.is::<super::vector::Damaged>())
            })
        };
        chunks::is_damaged(self) || error.is_some_and(of_damage)
    }

    /// Deletes every file that `kept` does not name: those of merged segments, of earlier
    /// vectors, and those that a crash left.
    pub fn sweep(&mut self, kept: Option<&Saved>) {
        let mut named: Vec<&str> = kept.iter().flat_map(|saved| saved.parts.iter().map(|part| part.file.as_str())).collect();
        named.extend(kept.and_then(|saved| saved.vectors.as_deref()));
        named.extend(kept.iter().flat_map(|saved| saved.chunks.iter().flat_map(|(_, files)| files.iter().map(|(file, _)| file.as_str()))));
        self.segments.retain(|_, file| named.contains(&file.as_str()));
        if self.vectors.take_if(|(_, file)| !named.contains(&file.as_str())).is_some() {
            self.chains.clear();
        }
        let entries = std::fs::read_dir(&self.directory).into_iter().flatten().flatten();
        for name in entries.filter_map(|entry| entry.file_name().into_string().ok()).filter(|name| !named.contains(&name.as_str())) {
            if let Err(e) = std::fs::remove_file(self.directory.join(&name)) {
                crate::warn!("com.xgen.mongot.index.lucene", "Failed to delete a file of the index", "file" => name, "error" => e.to_string());
            }
        }
    }

    fn read_segment(&self, name: &str) -> Result<Segment> {
        let (file, payload_end, body) = open(&self.directory.join(name), Kind::Segment)?;
        let mut payload = vec![0; usize::try_from(payload_end - HEADER)?];
        file.read_exact_at(&mut payload, HEADER)?;
        let (mut segment, starts): (Segment, Vec<u64>) = postcard::from_bytes(&payload)?;
        ensure!(
            Sources::written_bytes(starts.last().copied().unwrap_or_default()) == body - payload_end,
            "the sources do not fit the file"
        );
        ensure!(starts.len() == segment.len() + 1, "the sources do not fit the documents");
        segment.sources = Sources::in_file(file, payload_end, starts);
        Ok(segment)
    }
}

/// The payload of a file of `kind` without a body.
fn read<T: serde::de::DeserializeOwned>(path: &Path, kind: Kind) -> Result<T> {
    let (file, payload_end, _) = open(path, kind)?;
    read_payload(&file, payload_end)
}

/// The payload of an open file, which ends at `payload_end`.
fn read_payload<T: serde::de::DeserializeOwned>(mut file: &File, payload_end: u64) -> Result<T> {
    file.seek(SeekFrom::Start(HEADER))?;
    let mut scratch = vec![0; CHUNK];
    let (payload, _) = postcard::from_io((BufReader::new(file.take(payload_end - HEADER)), &mut scratch))?;
    Ok(payload)
}

impl Kind {
    fn magic(self) -> [u8; 8] {
        match self {
            Self::Segment => *b"mongotS\0",
            Self::Vectors => *b"mongotV\0",
            Self::Chunk => *b"mongotC\0",
        }
    }

    /// Whether the checksum at the end covers the body. The checksum covers only the payload when
    /// the body is in pages that have their own, which are checked when they are read: then opening
    /// the file does not read all of it.
    fn sums_body(self) -> bool {
        matches!(self, Self::Vectors)
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Segment => "segment",
            Self::Vectors => "vectors",
            Self::Chunk => "chunk",
        }
    }
}

/// Writes a file of `kind` with `payload`, and after it what `blob` writes. Gives its name and
/// where the payload ends.
fn write(
    directory: &Path,
    kind: Kind,
    payload: &impl Serialize,
    blob: impl FnOnce(&mut Checked) -> io::Result<()>,
) -> Result<(String, u64)> {
    let name = format!("{:016x}.{}", rand::random::<u64>(), kind.extension());
    let temporary = directory.join(format!("{name}.tmp"));
    let mut out = Checked {
        inner: BufWriter::new(File::options().write(true).create_new(true).open(&temporary)?),
        sum: crc32fast::Hasher::new(),
        written: 0,
    };
    out.write_all(&kind.magic())?;
    out.write_all(&FORMAT.to_le_bytes())?;
    postcard::to_io(payload, &mut out)?;
    let (payload_end, payload_sum) = (out.written, out.sum.clone());
    blob(&mut out)?;
    let Checked { mut inner, mut sum, .. } = out;
    if !kind.sums_body() {
        sum = payload_sum;
    }
    inner.write_all(&payload_end.to_le_bytes())?;
    inner.write_all(&sum.finalize().to_le_bytes())?;
    let path = directory.join(&name);
    sync(&inner.into_inner().map_err(io::IntoInnerError::into_error)?, &path)?;
    std::fs::rename(&temporary, path)?;
    Ok((name, payload_end))
}

/// Makes what was written to `path` survive a crash.
fn sync(file: &File, path: &Path) -> io::Result<()> {
    file.sync_all()?;
    synced(path);
    Ok(())
}

#[cfg(not(test))]
fn synced(_: &Path) {}

/// Records the sync for the tests of the order of writes.
#[cfg(test)]
fn synced(path: &Path) {
    SYNCED.with_borrow_mut(|synced| synced.push(path.to_owned()));
}

#[cfg(test)]
thread_local! {
    /// What this thread synced, in order, with markers that tests add.
    pub static SYNCED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Opens a file of `kind` and checks it. Gives where its payload ends and where its body ends.
fn open(path: &Path, kind: Kind) -> Result<(File, u64, u64)> {
    let file = File::open(path)?;
    let body =
        file.metadata()?.len().checked_sub(TRAILER).filter(|body| *body >= HEADER).ok_or_else(|| anyhow!("the file is cut short"))?;
    let (mut payload_end, mut sum) = ([0; 8], [0; 4]);
    file.read_exact_at(&mut payload_end, body)?;
    file.read_exact_at(&mut sum, body + 8)?;
    let summed = u64::from_le_bytes(payload_end).min(body);
    ensure!(checksum(&file, if kind.sums_body() { body } else { summed })? == u32::from_le_bytes(sum), "the checksum does not match");
    let (mut magic, mut format) = ([0; 8], [0; 4]);
    file.read_exact_at(&mut magic, 0)?;
    file.read_exact_at(&mut format, 8)?;
    ensure!(magic == kind.magic(), "the file holds no {}", kind.extension());
    ensure!(u32::from_le_bytes(format) == FORMAT, "the file has format {}, not {FORMAT}", u32::from_le_bytes(format));
    let payload_end = u64::from_le_bytes(payload_end);
    ensure!((HEADER..=body).contains(&payload_end), "the payload does not fit the file");
    Ok((file, payload_end, body))
}

fn checksum(file: &File, len: u64) -> io::Result<u32> {
    let (mut sum, mut buffer, mut done) = (crc32fast::Hasher::new(), vec![0; CHUNK], 0);
    while done < len {
        let chunk = buffer.get_mut(..usize::try_from(len - done).unwrap_or(CHUNK).min(CHUNK)).unwrap_or_default();
        file.read_exact_at(chunk, done)?;
        sum.update(chunk);
        done += u64::try_from(chunk.len()).unwrap_or(u64::MAX);
    }
    Ok(sum.finalize())
}

/// A file being written, with the checksum and the length of what was written so far.
struct Checked {
    inner: BufWriter<File>,
    sum: crc32fast::Hasher,
    written: u64,
}

impl Write for Checked {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        let done = bytes.get(..written).unwrap_or_default();
        self.sum.update(done);
        self.written += u64::try_from(done.len()).unwrap_or(u64::MAX);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A map in the order of its keys, so that the same index makes the same file.
pub fn sorted<S: serde::Serializer, K: Ord + Serialize, V: Serialize>(map: &HashMap<K, V>, serializer: S) -> Result<S::Ok, S::Error> {
    let mut entries: Vec<(&K, &V)> = map.iter().collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    serializer.collect_map(entries)
}

/// The `_id`s of a segment, each as a BSON document, because the files have no self-describing
/// format to hold a BSON value.
pub mod values {
    use super::*;

    pub fn serialize<S: serde::Serializer>(values: &[Option<Bson>], serializer: S) -> Result<S::Ok, S::Error> {
        let encode = |value: &Bson| bson::serialize_to_vec(&bson::doc! {"": value}).map_err(serde::ser::Error::custom);
        let encoded: Vec<Option<Vec<u8>>> = values.iter().map(|value| value.as_ref().map(encode).transpose()).collect::<Result<_, _>>()?;
        encoded.serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Option<Bson>>, D::Error> {
        let encoded = Vec::<Option<Value>>::deserialize(deserializer)?;
        Ok(encoded.into_iter().map(|value| value.map(|Value(value)| value)).collect())
    }

    /// A value read straight from its BSON bytes. Reading a whole document around each one took
    /// most of the time of a restore.
    struct Value(Bson);

    impl<'de> Deserialize<'de> for Value {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_bytes(ValueVisitor)
        }
    }

    struct ValueVisitor;

    impl serde::de::Visitor<'_> for ValueVisitor {
        type Value = Value;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a value as a BSON document")
        }

        fn visit_bytes<E: serde::de::Error>(self, bytes: &[u8]) -> Result<Value, E> {
            let document = bson::RawDocument::from_bytes(bytes).map_err(E::custom)?;
            let value = document.get("").map_err(E::custom)?.ok_or_else(|| E::custom("an _id without its value"))?;
            Bson::try_from(value).map(Value).map_err(E::custom)
        }
    }
}

#[cfg(test)]
#[path = "saved_tests.rs"]
mod tests;
