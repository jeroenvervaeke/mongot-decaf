//! The elements of vectors: how they compare, and how they are in a file.

use std::sync::Arc;

use super::kernels;
use crate::definition::VectorSimilarity;
use crate::engine::pages::Page;

/// An element of a vector.
pub trait Element: Copy + Default + Send + Sync + 'static {
    /// Its bytes in a file.
    const SIZE: usize;

    /// Its values as they are in a file, little-endian.
    fn write_le(values: &[Self], out: &mut Vec<u8>);

    fn read_le(bytes: &[u8]) -> Vec<Self> {
        let mut values = Vec::with_capacity(bytes.len() / Self::SIZE);
        Self::extend_le(bytes, &mut values);
        values
    }

    /// Adds the values of `bytes` to `values`.
    fn extend_le(bytes: &[u8], values: &mut Vec<Self>);

    fn into_page(values: Vec<Self>) -> Page;

    fn from_page(page: &Page) -> Option<Arc<[Self]>>;

    /// How near two vectors are, for vectors of unit length where that matters: a number that
    /// orders as the similarity does.
    fn near(similarity: VectorSimilarity, a: &[Self], b: &[Self]) -> f32;

    /// The squared length of a vector, 1 where the similarity does not need it.
    fn norm(_vector: &[Self]) -> f32 {
        1.0
    }

    /// A vector in a quarter of the memory, and what its elements are multiplied by to get about
    /// the original. `None` for elements that are small already.
    fn coarse(_vector: &[Self]) -> Option<(Vec<i8>, f32)> {
        None
    }
}

impl Element for f32 {
    const SIZE: usize = 4;

    fn write_le(values: &[Self], out: &mut Vec<u8>) {
        values.iter().for_each(|value| out.extend_from_slice(&value.to_le_bytes()));
    }

    fn extend_le(bytes: &[u8], values: &mut Vec<Self>) {
        values.extend(bytes.chunks_exact(4).filter_map(|value| <[u8; 4]>::try_from(value).ok()).map(Self::from_le_bytes));
    }

    fn into_page(values: Vec<Self>) -> Page {
        Page::F32(values.into())
    }

    fn from_page(page: &Page) -> Option<Arc<[Self]>> {
        if let Page::F32(values) = page { Some(values.clone()) } else { None }
    }

    #[inline]
    fn near(similarity: VectorSimilarity, a: &[Self], b: &[Self]) -> f32 {
        match similarity {
            VectorSimilarity::Euclidean => -kernels::simd::square_distance(a, b),
            VectorSimilarity::DotProduct | VectorSimilarity::Cosine => kernels::simd::dot(a, b),
        }
    }

    fn norm(vector: &[Self]) -> f32 {
        kernels::simd::cosine_dot(vector, vector)
    }

    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the values are rounded to -127 to 127")]
    fn coarse(vector: &[Self]) -> Option<(Vec<i8>, f32)> {
        let largest = vector.iter().fold(f32::MIN_POSITIVE, |largest, value| largest.max(value.abs()));
        let scale = largest / 127.0;
        Some((vector.iter().map(|value| (value / scale).round() as i8).collect(), scale))
    }
}

#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "only the order of the numbers counts")]
impl Element for i8 {
    const SIZE: usize = 1;

    fn write_le(values: &[Self], out: &mut Vec<u8>) {
        out.extend(values.iter().map(|value| value.cast_unsigned()));
    }

    fn extend_le(bytes: &[u8], values: &mut Vec<Self>) {
        values.extend(bytes.iter().map(|byte| byte.cast_signed()));
    }

    fn into_page(values: Vec<Self>) -> Page {
        Page::I8(values.into())
    }

    fn from_page(page: &Page) -> Option<Arc<[Self]>> {
        if let Page::I8(values) = page { Some(values.clone()) } else { None }
    }

    #[inline]
    fn near(similarity: VectorSimilarity, a: &[Self], b: &[Self]) -> f32 {
        match similarity {
            VectorSimilarity::Euclidean => -kernels::simd::square_distance_i8(a, b) as f32,
            VectorSimilarity::DotProduct | VectorSimilarity::Cosine => kernels::simd::dot_i8(a, b) as f32,
        }
    }

    fn norm(vector: &[Self]) -> f32 {
        kernels::simd::dot_i8(vector, vector) as f32
    }
}

/// Packed bits.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a vector has fewer than 2^24 bits")]
impl Element for u8 {
    const SIZE: usize = 1;

    fn write_le(values: &[Self], out: &mut Vec<u8>) {
        out.extend_from_slice(values);
    }

    fn extend_le(bytes: &[u8], values: &mut Vec<Self>) {
        values.extend_from_slice(bytes);
    }

    fn into_page(values: Vec<Self>) -> Page {
        Page::U8(values.into())
    }

    fn from_page(page: &Page) -> Option<Arc<[Self]>> {
        if let Page::U8(values) = page { Some(values.clone()) } else { None }
    }

    #[inline]
    fn near(_: VectorSimilarity, a: &[Self], b: &[Self]) -> f32 {
        -(kernels::simd::hamming(a, b) as f32)
    }
}
