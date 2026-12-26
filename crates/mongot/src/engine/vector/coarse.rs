//! How a coarse form of a vector is kept: its values, then the bytes of its scale and of its
//! squared length, so that a coarse comparison reads one place in memory.

use super::blocks::Blocks;

/// The bytes after the coarse form of a row: its scale and its squared length.
pub const TAIL: usize = 8;

/// A coarse form as `Rows::coarse` keeps it, with the scale and the squared length of the vector.
pub fn packed(mut coarse: Vec<i8>, scale: f32, norm: f32) -> Vec<i8> {
    coarse.extend(scale.to_le_bytes().into_iter().chain(norm.to_le_bytes()).map(u8::cast_signed));
    coarse
}

/// The coarse form, the scale and the squared length that [`packed`] put together.
#[inline]
pub fn unpacked(row: &[i8]) -> Option<(&[i8], f32, f32)> {
    let (coarse, tail) = row.split_last_chunk::<TAIL>()?;
    let [a, b, c, d, e, f, g, h] = tail.map(i8::cast_unsigned);
    Some((coarse, f32::from_le_bytes([a, b, c, d]), f32::from_le_bytes([e, f, g, h])))
}

/// The coarse forms are saved without rows, as they were when the scales were apart from them, so
/// that files stay as they were: a load makes them again from the vectors.
pub mod saved_coarse {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{Blocks, TAIL};

    pub fn serialize<S: Serializer>(coarse: &Blocks<i8>, serializer: S) -> Result<S::Ok, S::Error> {
        let width = coarse.width().saturating_sub(TAIL);
        (Blocks::<i8>::new(width), Blocks::<f32>::new(usize::from(width > 0))).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Blocks<i8>, D::Error> {
        let (coarse, _scales): (Blocks<i8>, Blocks<f32>) = Deserialize::deserialize(deserializer)?;
        Ok(Blocks::new(if coarse.width() > 0 { coarse.width() + TAIL } else { 0 }))
    }
}
