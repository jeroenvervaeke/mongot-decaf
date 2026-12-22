//! The chunks of the values of vectors: each commit adds one with the rows that are new since the
//! last, to the chain of their place, until a copy without the deleted rows starts a new chain.

use anyhow::{Result, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Files, Kind, read, write};
use crate::engine::vector::{ChunkReader, ChunkWriter, Place};

/// The chunks of a place, which hold its first rows of `generation`: each file with the row its
/// rows end at.
#[derive(Debug, Clone, Default)]
pub struct Chain {
    pub generation: u64,
    pub files: Vec<(String, usize)>,
}

impl Chain {
    fn rows(&self) -> usize {
        self.files.last().map_or(0, |(_, end)| *end)
    }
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
            let [(_, start), (_, end)] = pair else { break };
            if end - start > rows - from {
                return from;
            }
            from = *start;
        }
        match chain.files.first() {
            Some((_, end)) if *end <= rows - from => 0,
            _ => from,
        }
    }

    fn save(&mut self, place: Place, generation: u64, from: usize, rows: usize, values: &impl Serialize) -> Result<()> {
        let file = write(&self.files.directory, Kind::Chunk, values, |_| Ok(()))?;
        let chain = self.files.chains.entry(place).or_default();
        ensure!(chain.generation == generation, "the chunks of {place:?} are of other rows");
        chain.files.retain(|(_, end)| *end <= from);
        ensure!(chain.rows() == from, "the chunks of {place:?} hold {} rows, not {from}", chain.rows());
        chain.files.push((file, rows));
        Ok(())
    }
}

impl ChunkReader for Reader<'_> {
    fn load<T: DeserializeOwned>(&mut self, place: Place) -> Result<Vec<T>> {
        let files = self.named.iter().find(|(own, _)| *own == place).map(|(_, files)| files.as_slice()).unwrap_or_default();
        files.iter().map(|(file, _)| read(&self.files.directory.join(file), Kind::Chunk)).collect()
    }

    fn loaded(&mut self, place: Place, generation: u64, rows: usize) -> Result<()> {
        let files = self.named.iter().find(|(own, _)| *own == place).map(|(_, files)| files.clone()).unwrap_or_default();
        let chain = Chain { generation, files };
        ensure!(chain.rows() == rows, "the chunks of {place:?} name {} rows, but hold {rows}", chain.rows());
        self.files.chains.insert(place, chain);
        Ok(())
    }
}
