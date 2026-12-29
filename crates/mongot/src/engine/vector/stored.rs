//! The values of the vectors of rows. They are in memory until a commit has them in a chunk file;
//! then they are read from that file, a page of rows at a time, through a cache that every index
//! shares, so that memory does not grow with them. A page ends with its CRC32, which is checked
//! when the page is read. A row whose page cannot be read is lost: it has no values, so that
//! searches leave it out, and an index that has one cannot be saved again.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Write};
use std::ops::{Deref, Range};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::blocks::BLOCK;
use super::rows::Element;
use crate::engine::pages::{self, Caching};

/// The bytes a page of rows holds at most, unless one row is larger: searches read rows at random,
/// so a page is about what the disk reads at once.
const PAGE_BYTES: usize = 4096;
/// The pages that a scan reads at once past the cache, and [`ChunkFile::map_rows`] on each thread.
const RUN_PAGES: usize = 64;
/// A run of which fewer than one page in this many has accepted rows is read through the cache.
const FEW: usize = 4;

/// The values of rows, `width` per row. A clone is cheap and does not see later changes.
#[derive(Debug, Clone)]
pub struct Vectors<T> {
    width: usize,
    rows: usize,
    blocks: Arc<Vec<Block<T>>>,
    /// The rows in memory whose values could not be read from a file; they hold zeros.
    lost: Arc<BTreeSet<usize>>,
}

/// The error of a row whose values could not be read, which only damage to a file causes.
#[derive(Debug, thiserror::Error)]
#[error("a page of vectors in the index files is damaged")]
pub struct Damaged;

/// A chunk file whose body holds rows, in pages that each end with their CRC32. It stays readable
/// after it is deleted, for as long as rows refer to it.
#[derive(Debug)]
pub struct ChunkFile {
    file: File,
    /// The key of its pages in the cache, and of its runs of pages, which scans keep there.
    id: u64,
    runs: u64,
    /// Where the body starts.
    body: u64,
    width: usize,
    rows: usize,
    /// Whether a page could not be read, which is logged once per file.
    damaged: AtomicBool,
}

/// The values of a row, from memory or from a page in the cache.
pub enum RowRef<'a, T> {
    Memory(&'a [T]),
    Page(Arc<[T]>, usize, usize),
}

#[derive(Debug, Clone)]
enum Block<T> {
    Memory(Arc<Vec<T>>),
    /// Rows in files: from each row of the block on, the file and its row there.
    Disk(Arc<Vec<Extent>>),
}

#[derive(Debug, Clone)]
struct Extent {
    from: usize,
    file: Arc<ChunkFile>,
    row: usize,
}

impl<T: Element> Vectors<T> {
    pub fn new(width: usize) -> Self {
        Self { width, rows: 0, blocks: Arc::default(), lost: Arc::default() }
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// Adds a row of `width` values; one of another length is lost.
    pub fn push(&mut self, row: &[T]) {
        let width = self.width;
        let (rows, blocks, lost) = (self.rows, Arc::make_mut(&mut self.blocks), &mut self.lost);
        if rows.is_multiple_of(BLOCK) {
            let room = if blocks.is_empty() { 0 } else { BLOCK * width };
            blocks.push(Block::Memory(Arc::new(Vec::with_capacity(room))));
        }
        if let Some(last) = blocks.last_mut() {
            // Only the last block of rows read back from files can be in a file and not whole.
            if let Block::Disk(extents) = last {
                let (extents, first) = (extents.clone(), rows - rows % BLOCK);
                let mut values = Vec::with_capacity(BLOCK * width);
                for own in 0..rows % BLOCK {
                    let row = page_of::<T>(&extents, own, Caching::Keep).filter(|row| row.len() == width);
                    keep(&mut values, row.as_deref(), width, || Arc::make_mut(lost).insert(first + own));
                }
                *last = Block::Memory(Arc::new(values));
            }
            if let Block::Memory(values) = last {
                keep(Arc::make_mut(values), Some(row).filter(|row| row.len() == width), width, || Arc::make_mut(lost).insert(rows));
            }
        }
        self.rows += 1;
    }

    /// The values of a row, none for a row that does not exist or is lost.
    #[inline]
    pub fn row(&self, row: usize) -> RowRef<'_, T> {
        match self.blocks.get(row / BLOCK) {
            Some(Block::Memory(_)) if self.lost.contains(&row) => RowRef::Memory(&[]),
            Some(Block::Memory(values)) => {
                let start = row % BLOCK * self.width;
                RowRef::Memory(values.get(start..start + self.width).unwrap_or_default())
            }
            Some(Block::Disk(extents)) => page_of(extents, row % BLOCK, Caching::Keep).unwrap_or(RowRef::Memory(&[])),
            None => RowRef::Memory(&[]),
        }
    }

    /// Visits the accepted rows of `range` with their values, in order. A row whose values cannot
    /// be read is left out. Rows in files come a page at a time: from the cache when all of the rows
    /// fit in it, else read past the cache in runs of pages, so that a scan of more rows than the
    /// cache holds neither looks up every row nor pushes out what other searches read.
    pub fn scan(&self, range: Range<usize>, accepted: impl Fn(usize) -> bool, mut visit: impl FnMut(usize, &[T])) {
        let through = Through::of::<T>(self.width, self.rows);
        let mut row = range.start;
        while row < range.end {
            let (first, end) = (row - row % BLOCK, (row - row % BLOCK + BLOCK).min(range.end));
            match self.blocks.get(row / BLOCK) {
                Some(Block::Disk(extents)) => {
                    for (number, extent) in extents.iter().enumerate() {
                        let until = extents.get(number + 1).map_or(BLOCK, |next| next.from);
                        let own = (row - first).max(extent.from)..(end - first).min(until);
                        let to_row = |at: usize| first + extent.from + at - extent.row;
                        let rows = extent.row + own.start.saturating_sub(extent.from)..extent.row + own.end.saturating_sub(extent.from);
                        extent.file.scan(rows, through, |at| accepted(to_row(at)), |at, values| visit(to_row(at), values));
                    }
                }
                Some(Block::Memory(_)) | None => {
                    for row in (row..end).filter(|row| accepted(*row)) {
                        let values = self.row(row);
                        if values.len() == self.width {
                            visit(row, &values);
                        }
                    }
                }
            }
            row = end;
        }
    }

    /// The values of a row that is copied, as every row is when deleted ones are left out: it does
    /// not push out of the cache what queries read.
    pub fn row_to_copy(&self, row: usize) -> RowRef<'_, T> {
        match self.blocks.get(row / BLOCK) {
            Some(Block::Disk(extents)) => page_of(extents, row % BLOCK, Caching::Pass).unwrap_or(RowRef::Memory(&[])),
            _ => self.row(row),
        }
    }

    /// The file of a row that is in one, and its row there.
    fn located(&self, row: usize) -> Option<(&Arc<ChunkFile>, usize)> {
        let Some(Block::Disk(extents)) = self.blocks.get(row / BLOCK) else { return None };
        let own = row % BLOCK;
        let extent = extents.iter().rev().find(|extent| extent.from <= own)?;
        Some((&extent.file, extent.row + own - extent.from))
    }

    /// Adds the rows of a chunk file, which stay in the file.
    pub fn push_file(&mut self, file: &Arc<ChunkFile>) {
        let blocks = Arc::make_mut(&mut self.blocks);
        let mut row = 0;
        while row < file.rows {
            let own = self.rows % BLOCK;
            if own == 0 {
                blocks.push(Block::Disk(Arc::default()));
            }
            if let Some(Block::Disk(extents)) = blocks.last_mut() {
                Arc::make_mut(extents).push(Extent { from: own, file: file.clone(), row });
            }
            let taken = (BLOCK - own).min(file.rows - row);
            (row, self.rows) = (row + taken, self.rows + taken);
        }
    }

    /// Reads the whole blocks of rows that `files` hold from them from now on. `files` are where
    /// the rows start in them, in order, from row 0 on.
    pub fn offload(&mut self, files: &[(usize, Arc<ChunkFile>)]) {
        let covered = files.last().map_or(0, |(start, file)| start + file.rows).min(self.rows);
        let blocks = Arc::make_mut(&mut self.blocks);
        for (number, block) in blocks.iter_mut().enumerate().take(covered / BLOCK) {
            let first = number * BLOCK;
            let mut extents = Vec::new();
            for (start, file) in files.iter().filter(|(start, file)| start + file.rows > first && *start < first + BLOCK) {
                extents.push(Extent { from: start.saturating_sub(first), file: file.clone(), row: first.saturating_sub(*start) });
            }
            let same = matches!(block, Block::Disk(own) if own.len() == extents.len()
                && own.iter().zip(&extents).all(|(a, b)| a.from == b.from && a.row == b.row && Arc::ptr_eq(&a.file, &b.file)));
            if !same {
                *block = Block::Disk(Arc::new(extents));
            }
        }
    }

    /// Writes the rows from `from` up to `to`, in pages that each end with their CRC32. Rows in
    /// files are read past the cache, each page once. Fails with [`Damaged`] for a lost row.
    pub fn write_rows(&self, from: usize, to: usize, out: &mut dyn Write) -> io::Result<()> {
        let rows = page_rows::<T>(self.width);
        let (mut page, mut read) = (Vec::with_capacity(rows * self.width * T::SIZE), None);
        let damaged = || io::Error::new(io::ErrorKind::InvalidData, Damaged);
        for first in (from..to).step_by(rows) {
            page.clear();
            for row in first..to.min(first + rows) {
                let Some((file, own)) = self.located(row) else {
                    let values = self.row(row);
                    T::write_le(Some(&*values).filter(|values| values.len() == self.width).ok_or_else(damaged)?, &mut page);
                    continue;
                };
                let (per_page, width) = (page_rows::<T>(file.width), file.width);
                let key = (file.id, own / per_page);
                if read.as_ref().is_none_or(|(read, _)| *read != key) {
                    read = file.page::<T>(key.1, Caching::Pass).map(|values| (key, values));
                }
                let start = own % per_page * width;
                let values =
                    read.as_ref().and_then(|(_, values)| values.get(start..start + width)).filter(|values| values.len() == self.width);
                T::write_le(values.ok_or_else(damaged)?, &mut page);
            }
            pages::write_checked(&page, out)?;
        }
        Ok(())
    }

    /// Whether the values of a row can be read.
    pub fn is_readable(&self, row: usize) -> bool {
        self.row(row).len() == self.width
    }

    /// How many bytes of rows are in memory.
    #[cfg(test)]
    pub fn in_memory(&self) -> usize {
        let memory = |block: &Block<T>| if let Block::Memory(values) = block { values.len() } else { 0 };
        self.blocks.iter().map(memory).sum::<usize>() * T::SIZE
    }
}

/// The bytes of `rows` rows of `width` values in pages.
pub fn body_bytes<T: Element>(width: usize, rows: usize) -> u64 {
    u64::try_from(rows * width * T::SIZE + rows.div_ceil(page_rows::<T>(width)) * 4).unwrap_or(u64::MAX)
}

impl ChunkFile {
    /// A file whose body, from `body` on, holds `rows` rows of `width` values.
    pub fn new(file: File, body: u64, width: usize, rows: usize) -> Arc<Self> {
        Arc::new(Self { file, id: pages::file_id(), runs: pages::file_id(), body, width, rows, damaged: false.into() })
    }

    /// Whether a page of the file could not be read.
    pub fn is_damaged(&self) -> bool {
        self.damaged.load(Ordering::Relaxed)
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Visits the accepted rows of `rows` with their values, as [`Vectors::scan`] does.
    fn scan<T: Element>(&self, rows: Range<usize>, through: Through, accepted: impl Fn(usize) -> bool, mut visit: impl FnMut(usize, &[T])) {
        let (per_page, width) = (page_rows::<T>(self.width), self.width);
        let in_pages = |pages: Range<usize>| (pages.start * per_page).max(rows.start)..(pages.end * per_page).min(rows.end);
        // Visits the accepted rows of `rows` in `values`, which start at the row `first`.
        let mut visit_rows = |first: usize, values: &[T], rows: Range<usize>| {
            for row in rows.filter(|row| accepted(*row)) {
                let at = (row - first) * width;
                values.get(at..at + width).into_iter().for_each(|values| visit(row, values));
            }
        };
        let pages = rows.start / per_page..rows.end.div_ceil(per_page);
        let all_pages = self.rows.div_ceil(per_page);
        let mut buffers = Buffers::default();
        // Runs start at a multiple of their length, so that each one has a place in the cache.
        for start in (pages.start - pages.start % RUN_PAGES..pages.end).step_by(RUN_PAGES) {
            let whole = start..(start + RUN_PAGES).min(all_pages);
            let run = whole.start.max(pages.start)..whole.end.min(pages.end);
            if let Some(values) = (through == Through::Cache).then(|| self.cached_run::<T>(whole)).flatten() {
                visit_rows(start * per_page, &values, in_pages(run));
                continue;
            }
            // Few accepted pages are read through the cache, as single rows are: a filter that
            // keeps few rows finds them there the next time. Else only the pages with accepted
            // rows are read, past the cache, those next to each other at once.
            let wanted: Vec<usize> = run.clone().filter(|page| in_pages(*page..page + 1).any(&accepted)).collect();
            if wanted.len() * FEW < run.len() {
                for page in wanted {
                    let values = self.page::<T>(page, Caching::Keep);
                    values.into_iter().for_each(|values| visit_rows(page * per_page, &values, in_pages(page..page + 1)));
                }
                continue;
            }
            for span in wanted.chunk_by(|a, b| a + 1 == *b) {
                let from = span.first().copied().unwrap_or_default();
                let mut visit_page = |page: usize, values: &[T]| visit_rows(page * per_page, values, in_pages(page..page + 1));
                self.run(from..from + span.len(), &mut buffers, &mut visit_page);
            }
        }
    }

    /// The values of a whole run of pages from the cache, read into it if they are not there yet.
    /// None when a page of the run cannot be read.
    fn cached_run<T: Element>(&self, run: Range<usize>) -> Option<Arc<[T]>> {
        let load = || {
            let (mut values, mut whole) = (Vec::new(), 0);
            self.run(run.clone(), &mut Buffers::default(), |_, page: &[T]| {
                values.extend_from_slice(page);
                whole += 1;
            });
            (whole == run.len()).then(|| T::into_page(values)).ok_or(io::ErrorKind::InvalidData.into())
        };
        let found = pages::page(self.runs, u64::try_from(run.start).unwrap_or(u64::MAX), Caching::Keep, load);
        found.ok().and_then(|page| T::from_page(&page))
    }

    /// Visits the pages of a run that can be read, read past the cache at once.
    fn run<T: Element>(&self, pages: Range<usize>, buffers: &mut Buffers<T>, mut visit_page: impl FnMut(usize, &[T])) {
        let per_page = page_rows::<T>(self.width);
        let stride = per_page * self.width * T::SIZE + 4;
        let end = (pages.end * per_page).min(self.rows);
        let len = (end.saturating_sub(pages.start * per_page)) * self.width * T::SIZE + pages.len() * 4;
        buffers.bytes.resize(len, 0);
        let offset = self.body + u64::try_from(stride * pages.start).unwrap_or(u64::MAX);
        if let Err(e) = self.file.read_exact_at(&mut buffers.bytes, offset) {
            self.warn(&e);
            return;
        }
        for (page, checked) in pages.zip(buffers.bytes.chunks(stride)) {
            let (bytes, sum) = checked.split_at(checked.len().saturating_sub(4));
            if sum == crc32fast::hash(bytes).to_le_bytes() {
                buffers.values.clear();
                T::extend_le(bytes, &mut buffers.values);
                visit_page(page, &buffers.values);
            } else {
                self.warn(&io::Error::new(io::ErrorKind::InvalidData, "the checksum of a page does not match"));
            }
        }
    }

    /// Logs the first page of the file that cannot be read.
    fn warn(&self, e: &io::Error) {
        if !self.damaged.swap(true, Ordering::Relaxed) {
            crate::warn!("com.xgen.mongot.index.lucene", "Failed to read vectors from the disk", "error" => e.to_string());
        }
    }

    /// Hands what `each` gives for every row to `sink`, in order. The pages are read in long runs,
    /// a few in parallel at a time, past the cache. Fails at a page that does not match its
    /// checksum, and when `sink` fails.
    pub fn map_rows<T: Element, R: Send>(
        &self,
        each: impl Fn(&[T]) -> R + Sync,
        mut sink: impl FnMut(R) -> io::Result<()>,
    ) -> io::Result<()> {
        let per_page = page_rows::<T>(self.width);
        let page_bytes = per_page * self.width * T::SIZE;
        let pages = self.rows.div_ceil(per_page);
        let run = |first: usize| -> io::Result<Vec<R>> {
            let rows = (self.rows - first * per_page).min(RUN_PAGES * per_page);
            let mut bytes = vec![0; rows * self.width * T::SIZE + rows.div_ceil(per_page) * 4];
            self.file.read_exact_at(&mut bytes, self.body + u64::try_from(first * (page_bytes + 4)).unwrap_or(u64::MAX))?;
            let mut made = Vec::with_capacity(rows);
            for page in bytes.chunks(page_bytes + 4) {
                let (values, sum) = page.split_at(page.len().saturating_sub(4));
                if sum != crc32fast::hash(values).to_le_bytes() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, Damaged));
                }
                made.extend(T::read_le(values).chunks_exact(self.width.max(1)).map(&each));
            }
            Ok(made)
        };
        let firsts: Vec<usize> = (0..pages).step_by(RUN_PAGES).collect();
        for group in firsts.chunks(rayon::current_num_threads().max(1)) {
            let runs: Vec<Vec<R>> = group.par_iter().map(|first| run(*first)).collect::<io::Result<_>>()?;
            runs.into_iter().flatten().try_for_each(&mut sink)?;
        }
        Ok(())
    }

    /// A page of values, read and checked once and then kept in the cache while it is used.
    fn page<T: Element>(&self, page: usize, caching: Caching) -> Option<Arc<[T]>> {
        let load = || {
            let per_page = page_rows::<T>(self.width);
            let rows = per_page.min(self.rows.saturating_sub(page * per_page));
            let stride = u64::try_from((per_page * self.width * T::SIZE + 4) * page).unwrap_or(u64::MAX);
            let bytes = pages::read_checked(&self.file, self.body + stride, rows * self.width * T::SIZE)?;
            Ok(T::into_page(T::read_le(&bytes)))
        };
        let found = pages::page(self.id, u64::try_from(page).unwrap_or(u64::MAX), caching, load);
        match found {
            Ok(page) => T::from_page(&page),
            Err(e) => {
                self.warn(&e);
                None
            }
        }
    }
}

impl<T> Deref for RowRef<'_, T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        match self {
            Self::Memory(values) => values,
            Self::Page(page, start, end) => page.get(*start..*end).unwrap_or_default(),
        }
    }
}

/// Every row with its values, so that an index without files encodes all of it. Fails for a lost
/// row.
impl<T: Element + Serialize> Serialize for Vectors<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !(0..self.rows).all(|row| self.is_readable(row)) {
            return Err(serde::ser::Error::custom(Damaged));
        }
        let values: Vec<T> = (0..self.rows).flat_map(|row| self.row(row).to_vec()).collect();
        (self.width, self.rows, values).serialize(serializer)
    }
}

impl<'de, T: Element + Deserialize<'de>> Deserialize<'de> for Vectors<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (width, rows, values): (usize, usize, Vec<T>) = Deserialize::deserialize(deserializer)?;
        let mut vectors = Self::new(width);
        values.chunks(width.max(1)).take(rows).for_each(|row| vectors.push(row));
        (vectors.rows..rows).for_each(|_| vectors.push(&[]));
        Ok(vectors)
    }
}

/// What reads past the cache reuse.
struct Buffers<T> {
    bytes: Vec<u8>,
    values: Vec<T>,
}

impl<T> Default for Buffers<T> {
    fn default() -> Self {
        Self { bytes: Vec::new(), values: Vec::new() }
    }
}

/// How a scan reads the pages of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Through {
    Cache,
    /// Past the cache, in runs of pages.
    Runs,
}

impl Through {
    fn of<T: Element>(width: usize, rows: usize) -> Self {
        if pages::fits(body_bytes::<T>(width, rows)) { Self::Cache } else { Self::Runs }
    }
}

/// The row `own` of a block in files.
fn page_of<T: Element>(extents: &[Extent], own: usize, caching: Caching) -> Option<RowRef<'static, T>> {
    let extent = extents.iter().rev().find(|extent| extent.from <= own)?;
    let row = extent.row + own - extent.from;
    let per_page = page_rows::<T>(extent.file.width);
    let page = extent.file.page::<T>(row / per_page, caching)?;
    let start = row % per_page * extent.file.width;
    Some(RowRef::Page(page, start, start + extent.file.width))
}

/// How many rows of `width` values a page holds.
fn page_rows<T: Element>(width: usize) -> usize {
    (PAGE_BYTES / (width * T::SIZE).max(1)).max(1)
}

/// Adds `row` to `values`, or zeros and calls `lose` when there is none, so that the rows after
/// it keep their place.
fn keep<T: Element>(values: &mut Vec<T>, row: Option<&[T]>, width: usize, lose: impl FnOnce() -> bool) {
    match row {
        Some(row) => values.extend_from_slice(row),
        None => {
            values.resize(values.len() + width, T::default());
            lose();
        }
    }
}

#[cfg(test)]
#[path = "stored_tests.rs"]
mod tests;
