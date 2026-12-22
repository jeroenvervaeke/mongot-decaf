//! The vectors of an index in files. Rows only grow until a copy without the deleted ones takes
//! their place, so the values of new rows are written once, to chunks, and only what changes in
//! place, the graphs and the deletions, is written again at every commit, as the skeleton.

use std::sync::Arc;

use anyhow::{Result, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::blocks::Blocks;
use super::column::Column;
use super::rows::{Element, Rows, Serial};
use super::{Schema, VectorIndex};

/// Where the rows of one element type of one field are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Place {
    column: usize,
    kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
enum Kind {
    Floats,
    Bytes,
    Bits,
}

/// Writes the values of rows to chunks.
pub trait ChunkWriter {
    /// From which row the next chunk of `place` starts, when it has `rows` rows of `generation`;
    /// `rows` when the chunks hold them all.
    fn start(&mut self, place: Place, generation: u64, rows: usize) -> usize;
    /// Saves the values of the rows of `place` from `from` up to `rows`, in place of the chunks
    /// with rows from `from` on.
    fn save(&mut self, place: Place, generation: u64, from: usize, rows: usize, values: &impl Serialize) -> Result<()>;
}

/// Reads the values of rows from chunks.
pub trait ChunkReader {
    /// The values of the rows of `place`, chunk by chunk.
    fn load<T: DeserializeOwned>(&mut self, place: Place) -> Result<Vec<T>>;
    /// The chunks of `place` hold its `rows` rows of `generation`.
    fn loaded(&mut self, place: Place, generation: u64, rows: usize) -> Result<()>;
}

/// The values of some rows, one after the other.
#[derive(Serialize, Deserialize)]
struct Values<T> {
    rows: usize,
    data: Vec<T>,
    norms: Vec<f32>,
    coarse: Vec<i8>,
    scales: Vec<f32>,
    serials: Vec<Serial>,
    codes: Vec<u8>,
    corrections: Vec<(f32, usize)>,
}

impl VectorIndex {
    /// The index without the values of its rows, with graphs that upkeep does not change.
    pub fn skeleton(&self) -> Self {
        Self { columns: self.columns.iter().map(Column::skeleton).collect(), ..self.clone() }
    }

    /// Saves the values of the rows that the chunks do not hold yet.
    pub fn save_values(&self, chunks: &mut impl ChunkWriter) -> Result<()> {
        for (column, own) in self.columns.iter().enumerate() {
            save(chunks, Place { column, kind: Kind::Floats }, &own.floats)?;
            save(chunks, Place { column, kind: Kind::Bytes }, &own.bytes)?;
            save(chunks, Place { column, kind: Kind::Bits }, &own.bits)?;
        }
        Ok(())
    }

    /// Fills a skeleton with the values of its rows.
    pub fn load_values(&mut self, schema: &Arc<Schema>, chunks: &mut impl ChunkReader) -> Result<()> {
        ensure!(self.columns.len() == schema.fields.len(), "the vectors do not fit the definition");
        self.schema = schema.clone();
        for (column, own) in self.columns.iter_mut().enumerate() {
            load(chunks, Place { column, kind: Kind::Floats }, &mut own.floats)?;
            load(chunks, Place { column, kind: Kind::Bytes }, &mut own.bytes)?;
            load(chunks, Place { column, kind: Kind::Bits }, &mut own.bits)?;
        }
        Ok(())
    }
}

impl Column {
    fn skeleton(&self) -> Self {
        Self {
            floats: self.floats.skeleton(),
            bytes: self.bytes.skeleton(),
            bits: self.bits.skeleton(),
            quantizers: self.quantizers.clone(),
        }
    }
}

impl<T: Element> Rows<T> {
    fn skeleton(&self) -> Self {
        Self {
            data: Blocks::new(self.data.width),
            norms: Blocks::new(self.norms.width),
            coarse: Blocks::new(self.coarse.width),
            scales: Blocks::new(self.scales.width),
            serials: Blocks::new(self.serials.width),
            codes: Blocks::new(self.codes.width),
            corrections: Blocks::new(self.corrections.width),
            graph: self.graph.frozen(),
            ..self.clone()
        }
    }

    fn values(&self, from: usize) -> Values<T> {
        Values {
            rows: self.len().saturating_sub(from),
            data: self.data.values_from(from),
            norms: self.norms.values_from(from),
            coarse: self.coarse.values_from(from),
            scales: self.scales.values_from(from),
            serials: self.serials.values_from(from),
            codes: self.codes.values_from(from),
            corrections: self.corrections.values_from(from),
        }
    }

    fn extend(&mut self, values: &Values<T>) -> Result<()> {
        let Values { rows, data, norms, coarse, scales, serials, codes, corrections } = values;
        self.data.push_rows(data, *rows)?;
        self.norms.push_rows(norms, *rows)?;
        self.coarse.push_rows(coarse, *rows)?;
        self.scales.push_rows(scales, *rows)?;
        self.serials.push_rows(serials, *rows)?;
        self.codes.push_rows(codes, *rows)?;
        self.corrections.push_rows(corrections, *rows)
    }
}

impl<T: Clone> Blocks<T> {
    /// The values of the rows from `from` on.
    fn values_from(&self, from: usize) -> Vec<T> {
        (from..self.rows).flat_map(|row| self.row(row).iter().cloned()).collect()
    }

    /// Adds `rows` rows of `width` values each.
    fn push_rows(&mut self, values: &[T], rows: usize) -> Result<()> {
        ensure!(rows.checked_mul(self.width) == Some(values.len()), "{} values do not make {rows} rows of {}", values.len(), self.width);
        if self.width == 0 {
            (0..rows).for_each(|_| self.push(&[]));
        }
        values.chunks(self.width.max(1)).for_each(|row| self.push(row));
        Ok(())
    }
}

fn save<T: Element + Serialize>(chunks: &mut impl ChunkWriter, place: Place, rows: &Rows<T>) -> Result<()> {
    let from = chunks.start(place, rows.generation, rows.len());
    if from < rows.len() {
        chunks.save(place, rows.generation, from, rows.len(), &rows.values(from))?;
    }
    Ok(())
}

fn load<T: Element + DeserializeOwned>(chunks: &mut impl ChunkReader, place: Place, rows: &mut Rows<T>) -> Result<()> {
    for values in chunks.load::<Values<T>>(place)? {
        rows.extend(&values)?;
    }
    ensure!(rows.graph.len() <= rows.len(), "the graph has rows the vectors do not have");
    ensure!(rows.dead.len() == rows.len().div_ceil(64), "the deletions do not fit the vectors");
    chunks.loaded(place, rows.generation, rows.len())
}
