//! The vectors of an index in files. Rows only grow until a copy without the deleted ones takes
//! their place, so the values of new rows are written once, to chunks, and only what changes in
//! place, the graphs and the deletions, is written again at every commit, as the skeleton. The
//! values of the vectors stay in the chunk files (`stored`).

use std::fs::File;
use std::io;
use std::sync::Arc;

use anyhow::{Result, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::blocks::Blocks;
use super::coarse::Coarse;
use super::column::Column;
use super::rows::{Element, Rows, Serial};
use super::stored::{ChunkFile, Vectors};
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
    /// with rows from `from` on (`rows` is from, up to, and the width of a vector): `values` as the payload and what `body` writes, the vectors of
    /// `width` values, after it.
    fn save(
        &mut self,
        place: Place,
        generation: u64,
        rows: (usize, usize, usize),
        values: &impl Serialize,
        body: &dyn Fn(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<()>;
}

/// Reads the values of rows from chunks.
pub trait ChunkReader {
    /// The payload of each chunk of `place`, with its file.
    fn load<V: DeserializeOwned>(&mut self, place: Place) -> Result<Vec<Chunk<V>>>;
    /// The chunks of `place` hold its `rows` rows of `generation`, in `files`.
    fn loaded(&mut self, place: Place, generation: u64, rows: usize, files: Vec<Arc<ChunkFile>>) -> Result<()>;
}

/// A chunk as it is read: its payload, its file and where the body is in the file.
pub struct Chunk<V> {
    pub payload: V,
    pub file: File,
    pub body: std::ops::Range<u64>,
}

/// The chunk files of each place: of which rows they are, and where in the rows each one starts.
pub type Disk = Vec<(Place, u64, Vec<(usize, Arc<ChunkFile>)>)>;

/// The values of some rows but their vectors, which follow them in the file. The coarse forms
/// of the vectors are made again from them.
#[derive(Serialize, Deserialize)]
struct Values {
    rows: usize,
    norms: Vec<f32>,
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

    /// Reads the vectors that `disk` holds from the files from now on, for rows that are still
    /// those the files were written from.
    pub fn offload(&mut self, disk: &Disk) {
        for (place, generation, files) in disk {
            let Some(column) = self.columns.get_mut(place.column) else { continue };
            match place.kind {
                Kind::Floats => offload(&mut column.floats, *generation, files),
                Kind::Bytes => offload(&mut column.bytes, *generation, files),
                Kind::Bits => offload(&mut column.bits, *generation, files),
            }
        }
    }

    /// How many bytes of vectors are in memory.
    #[cfg(test)]
    pub fn vectors_in_memory(&self) -> usize {
        let column = |own: &Column| own.floats.data.in_memory() + own.bytes.data.in_memory() + own.bits.data.in_memory();
        self.columns.iter().map(column).sum()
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
            data: Vectors::new(self.data.width()),
            norms: Blocks::new(self.norms.width),
            coarse: Coarse::new(self.coarse.width()),
            serials: Blocks::new(self.serials.width),
            codes: Blocks::new(self.codes.width),
            corrections: Blocks::new(self.corrections.width),
            graph: self.graph.frozen(),
            ..self.clone()
        }
    }

    fn values(&self, from: usize) -> Values {
        Values {
            rows: self.len().saturating_sub(from),
            norms: self.norms.values_from(from),
            serials: self.serials.values_from(from),
            codes: self.codes.values_from(from),
            corrections: self.corrections.values_from(from),
        }
    }

    fn extend(&mut self, values: &Values, file: &Arc<ChunkFile>) -> Result<()> {
        let Values { rows, norms, serials, codes, corrections } = values;
        ensure!(file.rows() == *rows, "the chunk holds {} vectors, not {rows}", file.rows());
        self.data.push_file(file);
        self.norms.push_rows(norms, *rows)?;
        self.add_coarse(file)?;
        self.serials.push_rows(serials, *rows)?;
        self.codes.push_rows(codes, *rows)?;
        self.corrections.push_rows(corrections, *rows)
    }
}

impl<T: Element> Rows<T> {
    /// Adds the coarse forms of the rows of `file`, from their vectors. Fails when a page of them
    /// cannot be read, so that the index is built again.
    fn add_coarse(&mut self, file: &ChunkFile) -> Result<()> {
        if !self.coarse.is_kept() {
            return Ok(());
        }
        let (coarse, norms) = (&mut self.coarse, &self.norms);
        file.map_rows(T::coarse, |made| {
            let damaged = || io::Error::new(io::ErrorKind::InvalidData, super::Damaged);
            let norm = norms.get(coarse.len()).copied();
            let ((row, scale), norm) = made.zip(norm).filter(|((row, _), _)| row.len() == coarse.width()).ok_or_else(damaged)?;
            coarse.push(&row, scale, norm);
            Ok(())
        })?;
        Ok(())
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

fn save<T: Element>(chunks: &mut impl ChunkWriter, place: Place, rows: &Rows<T>) -> Result<()> {
    let (from, len) = (chunks.start(place, rows.generation, rows.len()), rows.len());
    if from < len {
        let body = |out: &mut dyn io::Write| rows.data.write_rows(from, len, out);
        chunks.save(place, rows.generation, (from, len, rows.data.width()), &rows.values(from), &body)?;
    }
    Ok(())
}

fn offload<T: Element>(rows: &mut Rows<T>, generation: u64, files: &[(usize, Arc<ChunkFile>)]) {
    if rows.generation == generation {
        rows.data.offload(files);
    }
}

fn load<T: Element>(chunks: &mut impl ChunkReader, place: Place, rows: &mut Rows<T>) -> Result<()> {
    let mut files = Vec::new();
    for Chunk { payload: values, file, body } in chunks.load::<Values>(place)? {
        let bytes = super::stored::body_bytes::<T>(rows.data.width(), values.rows);
        ensure!(body.end - body.start == bytes, "the chunk has {} bytes of vectors, not {bytes}", body.end - body.start);
        let file = ChunkFile::new(file, body.start, rows.data.width(), values.rows);
        rows.extend(&values, &file)?;
        files.push(file);
    }
    ensure!(rows.graph.len() <= rows.len(), "the graph has rows the vectors do not have");
    ensure!(rows.dead.len() == rows.len().div_ceil(64), "the deletions do not fit the vectors");
    chunks.loaded(place, rows.generation, rows.len(), files)
}
