//! The chunks of the values of vectors: each commit adds one with the rows that are new since the
//! last, to the chain of their place, until a copy without the deleted rows starts a new chain.

use std::fs::File;
use std::io;
use std::sync::Arc;

use anyhow::{Result, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Files, Kind, open, read_payload, write};
use crate::engine::vector::{Chunk, ChunkFile, ChunkReader, ChunkWriter, Disk, Place};

/// The chunks of a place, which hold its first rows of `generation`.
#[derive(Debug, Clone, Default)]
pub struct Chain {
    pub generation: u64,
    pub files: Vec<Link>,
}

/// A chunk: its name, the row its rows end at, and the open file.
#[derive(Debug, Clone)]
pub struct Link {
    pub name: String,
    pub end: usize,
    pub file: Arc<ChunkFile>,
}

impl Chain {
    fn rows(&self) -> usize {
        self.files.last().map_or(0, |link| link.end)
    }
}

/// Where the rows of each chain are in its files, for the live index to read them from there.
pub fn disk(files: &Files) -> Disk {
    let starts = |chain: &Chain| chain.files.iter().map(|link| (link.end - link.file.rows(), link.file.clone())).collect();
    files.chains.iter().map(|(place, chain)| (*place, chain.generation, starts(chain))).collect()
}

/// Whether a page of a chunk could not be read.
pub fn is_damaged(files: &Files) -> bool {
    files.chains.values().flat_map(|chain| &chain.files).any(|link| link.file.is_damaged())
}

/// Saves new rows to the chains of `files`, and remembers which places the index still has.
pub struct Writer<'a> {
    pub files: &'a mut Files,
    pub places: Vec<Place>,
}

/// Loads rows from the chunks that a commit named, and takes over their chains.
pub struct Reader<'a> {
    pub files: &'a mut Files,
    pub named: &'a [(Place, Vec<(String, usize)>)],
}

impl ChunkWriter for Writer<'_> {
    /// A new chunk takes the place of the chunks before it that are no larger, as a binary counter
    /// does: there are few chunks, and a row is written again once per doubling of the rows.
    fn start(&mut self, place: Place, generation: u64, rows: usize) -> usize {
        self.places.push(place);
        let chain = self.files.chains.entry(place).or_default();
        if chain.generation != generation || chain.rows() > rows {
            *chain = Chain { generation, files: Vec::new() };
        }
        let mut from = chain.rows();
        if from == rows {
            return from;
        }
        for pair in chain.files.windows(2).rev() {
            let [start, end] = pair else { break };
            if end.end - start.end > rows - from {
                return from;
            }
            from = start.end;
        }
        match chain.files.first() {
            Some(first) if first.end <= rows - from => 0,
            _ => from,
        }
    }

    fn save(
        &mut self,
        place: Place,
        generation: u64,
        (from, rows, width): (usize, usize, usize),
        values: &impl Serialize,
        body: &dyn Fn(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<()> {
        let (name, payload_end) = write(&self.files.directory, Kind::Chunk, values, |out| body(out))?;
        let file = ChunkFile::new(File::open(self.files.directory.join(&name))?, payload_end, width, rows - from);
        let chain = self.files.chains.entry(place).or_default();
        ensure!(chain.generation == generation, "the chunks of {place:?} are of other rows");
        chain.files.retain(|link| link.end <= from);
        ensure!(chain.rows() == from, "the chunks of {place:?} hold {} rows, not {from}", chain.rows());
        chain.files.push(Link { name, end: rows, file });
        Ok(())
    }
}

impl ChunkReader for Reader<'_> {
    fn load<V: DeserializeOwned>(&mut self, place: Place) -> Result<Vec<Chunk<V>>> {
        let files = self.named.iter().find(|(own, _)| *own == place).map(|(_, files)| files.as_slice()).unwrap_or_default();
        let read = |name: &String| -> Result<Chunk<V>> {
            let path = self.files.directory.join(name);
            let (file, payload_end, body_end) = open(&path, Kind::Chunk)?;
            Ok(Chunk { payload: read_payload(&file, payload_end)?, file, body: payload_end..body_end })
        };
        files.iter().map(|(name, _)| read(name)).collect()
    }

    fn loaded(&mut self, place: Place, generation: u64, rows: usize, opened: Vec<Arc<ChunkFile>>) -> Result<()> {
        let named = self.named.iter().find(|(own, _)| *own == place).map(|(_, files)| files.as_slice()).unwrap_or_default();
        ensure!(named.len() == opened.len(), "the chunks of {place:?} were not all read");
        let files = named.iter().zip(opened).map(|((name, end), file)| Link { name: name.clone(), end: *end, file }).collect();
        let chain = Chain { generation, files };
        ensure!(chain.rows() == rows, "the chunks of {place:?} name {} rows, but hold {rows}", chain.rows());
        self.files.chains.insert(place, chain);
        Ok(())
    }
}
