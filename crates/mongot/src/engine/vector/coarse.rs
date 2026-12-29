//! How the coarse forms of vectors are kept: the values of each row in lanes of 32, aligned as
//! the registers that the kernel loads them into, and apart from them the scale and the squared
//! length of every row. A row of 768 values then fills 12 cache lines instead of 13, and the
//! scales of all rows, a hundredth of the size, stay in the caches.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::blocks::Blocks;
use super::kernels;

/// 32 values of a coarse form, as aligned as an AVX2 register. The build tunes for processors
/// that load 32 unaligned bytes in two halves; an aligned load is one instruction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C, align(32))]
pub struct Lane(pub [i8; 32]);

/// The values in lanes, the last one filled up with zeros, which add nothing to a dot product.
pub fn lanes(values: &[i8]) -> Vec<Lane> {
    let lane = |values: &[i8]| {
        let mut lane = Lane::default();
        lane.0.iter_mut().zip(values).for_each(|(lane, value)| *lane = *value);
        lane
    };
    values.chunks(32).map(lane).collect()
}

#[derive(Debug, Clone)]
pub struct Coarse {
    /// How many values a row has.
    width: usize,
    values: Blocks<Lane>,
    /// The scale and the squared length of every row.
    tails: Blocks<f32>,
}

impl Coarse {
    /// No rows, of `width` values each; a width of 0 keeps none.
    pub fn new(width: usize) -> Self {
        Self { width, values: Blocks::new(width.div_ceil(32)), tails: Blocks::new(if width > 0 { 2 } else { 0 }) }
    }

    /// Whether rows have a coarse form.
    pub fn is_kept(&self) -> bool {
        self.width > 0
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Adds a row of `width` values.
    pub fn push(&mut self, values: &[i8], scale: f32, norm: f32) {
        self.values.push(&lanes(values));
        self.tails.push(&[scale, norm]);
    }

    /// Adds a row of others as it is.
    pub fn copy(&mut self, others: &Self, row: usize) {
        if let Some((values, scale, norm)) = others.row(row) {
            self.values.push(values);
            self.tails.push(&[scale, norm]);
        }
    }

    /// The values in lanes, the scale and the squared length of a row.
    #[inline]
    pub fn row(&self, row: usize) -> Option<(&[Lane], f32, f32)> {
        let (values, &[scale, norm]) = (self.values.row(row), self.tails.row(row)) else {
            return None;
        };
        Some((values, scale, norm))
    }

    /// Gets what [`Coarse::row`] reads ready.
    #[inline]
    pub fn prefetch(&self, row: usize) {
        kernels::prefetch(self.values.row(row));
        kernels::prefetch(self.tails.row(row));
    }
}

/// The coarse forms are saved without rows, as they were when the scales were apart from them, so
/// that files stay as they were: a load makes them again from the vectors.
impl Serialize for Coarse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let width = self.width();
        (Blocks::<i8>::new(width), Blocks::<f32>::new(usize::from(width > 0))).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Coarse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (values, _scales): (Blocks<i8>, Blocks<f32>) = Deserialize::deserialize(deserializer)?;
        Ok(Self::new(values.width()))
    }
}
