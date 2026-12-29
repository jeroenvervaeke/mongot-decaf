//! The source documents of a segment, for stored source and highlights. A large segment has them
//! in a file without a name, so that they take room in the page cache and not in this process.
//! The file lives as long as the segment, whatever happens to the index meanwhile. A saved segment
//! has them in its file, in blocks compressed with LZ4 as Lucene compresses its stored fields, each
//! followed by its CRC32 and read through the page cache, and after them where each block ends.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bson::Document;

use super::DocId;
use super::pages::{self, Caching, Page};
use super::window::at;

/// How many bytes of documents a segment keeps in memory.
const IN_MEMORY: usize = 1 << 20;

/// The bytes of sources in a block of a saved file, before its checksum: a few documents, as a
/// query reads the ones it returns at random.
const BLOCK: u64 = 1 << 14;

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
    layout: Layout,
    /// The documents that follow those in the file.
    memory: Vec<u8>,
}

/// How the sources are laid out in the file.
#[derive(Debug, Default)]
enum Layout {
    /// One after the other, in a file of this process.
    #[default]
    Plain,
    /// In compressed blocks with their checksums, in a saved file whose pages have this key in
    /// the cache; `ends` has where each block ends, from where the sources start.
    Checked { id: u64, ends: Vec<u64>, warned: AtomicBool },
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

    /// Sources that are in `file` from `offset` up to `end` as [`Self::write_to`] wrote them,
    /// starting at `starts`. Fails when the blocks do not fit there.
    pub fn in_file(file: File, (offset, end): (u64, u64), starts: Vec<u64>) -> io::Result<Self> {
        let in_file = starts.last().copied().unwrap_or_default();
        let blocks = usize::try_from(in_file.div_ceil(BLOCK)).map_err(|_| invalid("too many sources"))?;
        let table = u64::try_from(blocks * 8).map_err(|_| invalid("too many sources"))?;
        let at = end.checked_sub(table + 4).filter(|at| *at >= offset).ok_or_else(|| invalid("the sources do not fit the file"))?;
        let table = pages::read_checked(&file, at, blocks * 8)?;
        let ends: Vec<u64> = table.chunks_exact(8).filter_map(|end| <[u8; 8]>::try_from(end).ok()).map(u64::from_le_bytes).collect();
        if ends.last().copied().unwrap_or_default() != at - offset || !ends.is_sorted_by(|a, b| a < b) {
            return Err(invalid("the sources do not fit the file"));
        }
        let layout = Layout::Checked { id: pages::file_id(), ends, warned: AtomicBool::new(false) };
        Ok(Self { starts, file: Some(file), offset, in_file, layout, memory: Vec::new() })
    }

    /// Where the source of each document starts, and where the last one ends.
    pub fn starts(&self) -> &[u64] {
        &self.starts
    }

    /// Writes every source, one after the other, in compressed blocks that each end with their
    /// checksum, and then where each block ends, with its checksum.
    pub fn write_to(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let (mut block, mut ends, mut written) = (Vec::new(), Vec::new(), 0);
        for start in (0..self.end()).step_by(usize::try_from(BLOCK).unwrap_or(usize::MAX)) {
            block.resize(usize::try_from(BLOCK.min(self.end() - start)).unwrap_or_default(), 0);
            self.read_at(start, &mut block, Caching::Pass)?;
            let compressed = lz4_flex::compress(&block);
            pages::write_checked(&compressed, out)?;
            written += u64::try_from(compressed.len() + 4).unwrap_or(u64::MAX);
            ends.extend_from_slice(&written.to_le_bytes());
        }
        pages::write_checked(&ends, out)
    }

    /// The encoded source of a document.
    pub fn bytes(&self, doc: DocId) -> Option<Vec<u8>> {
        self.read_source(doc, Caching::Keep)
    }

    /// The encoded source of a document that is copied, as a merge copies every one: it does not
    /// push out of the cache what queries read.
    pub fn bytes_to_copy(&self, doc: DocId) -> Option<Vec<u8>> {
        self.read_source(doc, Caching::Pass)
    }

    fn read_source(&self, doc: DocId, caching: Caching) -> Option<Vec<u8>> {
        let (start, end) = (*self.starts.get(at(doc))?, *self.starts.get(at(doc) + 1)?);
        let mut bytes = vec![0; usize::try_from(end.checked_sub(start)?).ok()?];
        match self.read_at(start, &mut bytes, caching) {
            Ok(()) => Some(bytes),
            Err(e) => {
                if !matches!(&self.layout, Layout::Checked { warned, .. } if warned.swap(true, Ordering::Relaxed)) {
                    crate::warn!("com.xgen.mongot.index.lucene", "Failed to read source documents", "error" => e.to_string());
                }
                None
            }
        }
    }

    pub fn document(&self, doc: DocId) -> Option<Document> {
        // Not with serde, which reads `{"$numberLong": "5"}` as a number (`bsonx::FromRaw`).
        Document::from_reader(self.bytes(doc)?.as_slice()).ok()
    }

    /// Fills `bytes` with the sources from `start` on.
    fn read_at(&self, start: u64, bytes: &mut [u8], caching: Caching) -> io::Result<()> {
        let (mut at, mut done) = (start, 0);
        while done < bytes.len() {
            let left = bytes.get_mut(done..).unwrap_or_default();
            let read = if let Some(own) = at.checked_sub(self.in_file) {
                let own = usize::try_from(own).unwrap_or(usize::MAX);
                let from = self.memory.get(own..own + left.len()).ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
                left.copy_from_slice(from);
                left.len()
            } else {
                let left = left.get_mut(..usize::try_from(self.in_file - at).unwrap_or(usize::MAX).min(left.len())).unwrap_or_default();
                self.read_file(at, left, caching)?
            };
            done += read;
            at += u64::try_from(read).unwrap_or_default();
        }
        Ok(())
    }

    /// Reads from `start` on, of what is in the file, into `bytes`, and gives how many it read.
    fn read_file(&self, start: u64, bytes: &mut [u8], caching: Caching) -> io::Result<usize> {
        let file = self.file.as_ref().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let Layout::Checked { id, ends, .. } = &self.layout else {
            file.read_exact_at(bytes, self.offset + start)?;
            return Ok(bytes.len());
        };
        let number = start / BLOCK;
        let len = usize::try_from(BLOCK.min(self.in_file - number * BLOCK)).unwrap_or(0);
        let place = usize::try_from(number).unwrap_or(usize::MAX);
        let from = place.checked_sub(1).map_or(Some(0), |before| ends.get(before).copied());
        let (from, to) = from.zip(ends.get(place).copied()).ok_or_else(|| invalid("no such block of sources"))?;
        let compressed = usize::try_from(to.saturating_sub(from + 4)).unwrap_or(0);
        let read = || {
            let block = pages::read_checked(file, self.offset + from, compressed)?;
            let block = lz4_flex::decompress(&block, len).map_err(|e| invalid(&e.to_string()))?;
            if block.len() != len {
                return Err(invalid("a block of sources has another size"));
            }
            Ok(Page::U8(block.into()))
        };
        let Page::U8(block) = pages::page(*id, number, caching, read)? else { return Err(io::ErrorKind::InvalidData.into()) };
        let from = usize::try_from(start % BLOCK).unwrap_or(usize::MAX);
        let taken = block.get(from..).unwrap_or_default().len().min(bytes.len());
        bytes.get_mut(..taken).unwrap_or_default().copy_from_slice(block.get(from..from + taken).unwrap_or_default());
        if taken == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(taken)
    }

    fn end(&self) -> u64 {
        self.in_file + u64::try_from(self.memory.len()).unwrap_or_default()
    }

    /// Moves what is in memory to the file. If the disk does not take it, it stays in memory.
    fn spill(&mut self) {
        if matches!(self.layout, Layout::Checked { .. }) {
            return;
        }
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

fn invalid(problem: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, problem.to_owned())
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

    #[test]
    fn saved_sources_are_compressed_and_read_back() {
        let source = |doc: u32| bson::doc! {"_id": doc, "text": "the same words again ".repeat(50)};
        let mut sources = Sources::default();
        (0..200).for_each(|doc| sources.push(&bson::serialize_to_vec(&source(doc)).unwrap()));
        sources.finish();
        let mut written = b"before".to_vec();
        sources.write_to(&mut written).unwrap();
        let (raw, len) = (sources.starts().last().copied().unwrap(), u64::try_from(written.len()).unwrap());
        assert!(len < raw / 4, "{len} of {raw}");
        let path = crate::scratch::Scratch::new("sources");
        std::fs::write(&path, &written).unwrap();
        let saved = Sources::in_file(File::open(&path).unwrap(), (6, len), sources.starts().to_vec()).unwrap();
        assert!((0..200).all(|doc| saved.document(doc) == Some(source(doc))));
        assert!(Sources::in_file(File::open(&path).unwrap(), (6, len - 1), sources.starts().to_vec()).is_err());
    }
}
