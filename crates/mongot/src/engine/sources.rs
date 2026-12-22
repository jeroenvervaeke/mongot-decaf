//! The source documents of a segment, for stored source and highlights. A large segment has them
//! in a file without a name, so that they take room in the page cache and not in this process.
//! The file lives as long as the segment, whatever happens to the index meanwhile.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use bson::Document;

use super::DocId;
use super::window::at;

/// How many bytes of documents a segment keeps in memory.
const IN_MEMORY: usize = 1 << 20;

/// Where the files are made; the directory for temporary files if it is not set.
pub static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();

#[derive(Debug, Default)]
pub struct Sources {
    /// Where the source of each document starts, and where the last one ends. Embedded documents
    /// have an empty one.
    starts: Vec<u64>,
    file: Option<File>,
    /// Where the sources start in the file, which may hold other things before them.
    offset: u64,
    in_file: u64,
    /// The documents that follow those in the file.
    memory: Vec<u8>,
}

impl Sources {
    /// Adds the source of the next document, which is empty for an embedded one.
    pub fn push(&mut self, source: &[u8]) {
        self.starts.push(self.end());
        self.memory.extend_from_slice(source);
        if self.memory.len() > IN_MEMORY {
            self.spill();
        }
    }

    /// No more documents follow.
    pub fn finish(&mut self) {
        self.starts.push(self.end());
        self.starts.shrink_to_fit();
        if self.file.is_some() {
            self.spill();
        }
        self.memory.shrink_to_fit();
    }

    /// Sources that are in `file` from `offset` on, one after the other, starting at `starts`.
    pub fn in_file(file: File, offset: u64, starts: Vec<u64>) -> Self {
        let in_file = starts.last().copied().unwrap_or_default();
        Self { starts, file: Some(file), offset, in_file, memory: Vec::new() }
    }

    /// Where the source of each document starts, and where the last one ends.
    pub fn starts(&self) -> &[u64] {
        &self.starts
    }

    /// Writes every source, one after the other.
    pub fn write_to(&self, out: &mut impl io::Write) -> io::Result<()> {
        let mut buffer = vec![0; IN_MEMORY];
        let mut done = 0;
        while let (Some(file), Some(left)) = (&self.file, self.in_file.checked_sub(done).filter(|left| *left > 0)) {
            let chunk = buffer.get_mut(..usize::try_from(left).unwrap_or(IN_MEMORY).min(IN_MEMORY)).unwrap_or_default();
            file.read_exact_at(chunk, self.offset + done)?;
            out.write_all(chunk)?;
            done += u64::try_from(chunk.len()).unwrap_or_default();
        }
        out.write_all(&self.memory)
    }

    /// The encoded source of a document.
    pub fn bytes(&self, doc: DocId) -> Option<Vec<u8>> {
        let (start, end) = (*self.starts.get(at(doc))?, *self.starts.get(at(doc) + 1)?);
        if let Some(first) = start.checked_sub(self.in_file) {
            let own = usize::try_from(first).ok()?..usize::try_from(end - self.in_file).ok()?;
            return self.memory.get(own).map(<[u8]>::to_vec);
        }
        let mut bytes = vec![0; usize::try_from(end - start).ok()?];
        self.file.as_ref()?.read_exact_at(&mut bytes, self.offset + start).ok()?;
        Some(bytes)
    }

    pub fn document(&self, doc: DocId) -> Option<Document> {
        // Not with serde, which reads `{"$numberLong": "5"}` as a number (`bsonx::FromRaw`).
        Document::from_reader(self.bytes(doc)?.as_slice()).ok()
    }

    fn end(&self) -> u64 {
        self.in_file + u64::try_from(self.memory.len()).unwrap_or_default()
    }

    /// Moves what is in memory to the file. If the disk does not take it, it stays in memory.
    fn spill(&mut self) {
        let mut write = || -> io::Result<()> {
            if self.file.is_none() {
                self.file = Some(unnamed_file()?);
            }
            self.file.as_ref().map_or(Ok(()), |file| file.write_all_at(&self.memory, self.offset + self.in_file))
        };
        match write() {
            Ok(()) => {
                self.in_file = self.end();
                self.memory.clear();
            }
            Err(e) => crate::warn!("com.xgen.mongot.index.lucene", "Keeping source documents in memory", "error" => e.to_string()),
        }
    }
}

fn unnamed_file() -> io::Result<File> {
    static NUMBER: AtomicU64 = AtomicU64::new(0);
    let directory = DIRECTORY.get().cloned().unwrap_or_else(std::env::temp_dir);
    let name = format!("sources-{}-{}.tmp", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed));
    let path = directory.join(name);
    let file = File::options().read(true).write(true).create_new(true).open(&path)?;
    std::fs::remove_file(path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::in_memory(10)]
    #[case::in_a_file(100_000)]
    fn documents_read_back(#[case] size: usize) {
        let mut sources = Sources::default();
        // A document that looks like extended JSON comes back as it is.
        let source = |doc: usize| bson::doc! {"_id": i64::try_from(doc).unwrap(), "text": "x".repeat(size), "n": {"$numberLong": "5"}};
        (0..30).for_each(|doc| {
            sources.push(&bson::serialize_to_vec(&source(doc)).unwrap());
            sources.push(&[]);
        });
        sources.finish();
        assert_eq!(sources.file.is_some(), size > 10);
        assert!((0..30).all(|doc| sources.document(u32::try_from(doc * 2).unwrap()) == Some(source(doc))));
        assert_eq!(sources.document(1), None);
    }
}
