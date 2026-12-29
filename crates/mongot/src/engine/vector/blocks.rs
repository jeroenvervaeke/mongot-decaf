//! Rows of values in blocks. A clone is cheap and does not see later changes: what is added goes
//! to new blocks, or to a copy of the last one.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Rows per block.
pub const BLOCK: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blocks<T> {
    /// Values per row.
    pub(super) width: usize,
    pub(super) blocks: Arc<Vec<Arc<Vec<T>>>>,
    pub(super) rows: usize,
}

impl<T: Clone> Blocks<T> {
    pub fn new(width: usize) -> Self {
        Self { width, blocks: Arc::default(), rows: 0 }
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// Adds a row of `width` values.
    pub fn push(&mut self, row: &[T]) {
        let blocks = Arc::make_mut(&mut self.blocks);
        if self.rows.is_multiple_of(BLOCK) {
            // Most indexes with one block are small, so only later ones start at their full size.
            let room = if blocks.is_empty() { 0 } else { BLOCK * self.width };
            blocks.push(Arc::new(Vec::with_capacity(room)));
        }
        if let Some(last) = blocks.last_mut() {
            Arc::make_mut(last).extend_from_slice(row);
        }
        self.rows += 1;
    }

    /// The values of a row, none for a row that does not exist.
    #[inline]
    pub fn row(&self, row: usize) -> &[T] {
        let start = row % BLOCK * self.width;
        self.blocks.get(row / BLOCK).and_then(|block| block.get(start..start + self.width)).unwrap_or_default()
    }

    /// The only value of a row, for blocks of width 1.
    #[inline]
    pub fn get(&self, row: usize) -> Option<&T> {
        self.row(row).first()
    }

    /// The values of each block.
    pub fn blocks(&self) -> impl Iterator<Item = &[T]> {
        self.blocks.iter().map(|block| block.as_slice())
    }
}
