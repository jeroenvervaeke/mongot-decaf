//! The source documents of a segment, for stored source and highlights. A large segment has them
//! in a file without a name, so that they take room in the page cache and not in this process.
//! The file lives as long as the segment, whatever happens to the index meanwhile. A saved segment
//! has them in its file, in blocks that each end with their CRC32, read through the page cache.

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
    /// In blocks with their checksums, in a saved file whose pages have this key in the cache.
    Checked { id: u64, warned: AtomicBool },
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

    /// Sources that are in `file` from `offset` on as [`Self::write_to`] wrote them, starting at
    /// `starts`.
    pub fn in_file(file: File, offset: u64, starts: Vec<u64>) -> Self {
        let in_file = starts.last().copied().unwrap_or_default();
        let layout = Layout::Checked { id: pages::file_id(), warned: AtomicBool::new(false) };
        Self { starts, file: Some(file), offset, in_file, layout, memory: Vec::new() }
    }

    /// The bytes that [`Self::write_to`] writes for `len` bytes of sources.
    pub fn written_bytes(len: u64) -> u64 {
        len + len.div_ceil(BLOCK) * 4
    }

    /// Where the source of each document starts, and where the last one ends.
    pub fn starts(&self) -> &[u64] {
        &self.starts
    }

    /// Writes every source, one after the other, in blocks that each end with their checksum.
    pub fn write_to(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let mut block = Vec::new();
        for start in (0..self.end()).step_by(usize::try_from(BLOCK).unwrap_or(usize::MAX)) {
            block.resize(usize::try_from(BLOCK.min(self.end() - start)).unwrap_or_default(), 0);
            self.read_at(start, &mut block, Caching::Pass)?;
            pages::write_checked(&block, out)?;
        }
        Ok(())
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
        let Layout::Checked { id, .. } = &self.layout else {
            file.read_exact_at(bytes, self.offset + start)?;
            return Ok(bytes.len());
        };
        let number = start / BLOCK;
        let len = BLOCK.min(self.in_file - number * BLOCK);
        let read =
            || Ok(Page::U8(pages::read_checked(file, self.offset + number * (BLOCK + 4), usize::try_from(len).unwrap_or(0))?.into()));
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
