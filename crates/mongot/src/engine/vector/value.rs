//! A vector as documents and queries give it: an array of numbers or a BSON vector
//! (binData subtype 9), as `util/bson/Vector.java` reads it.

use bson::spec::BinarySubtype;
use bson::{Binary, Bson};
use heck::ToShoutySnakeCase;

use super::kernels;

/// A vector by element type. A bit vector is packed, most significant bit first.
#[derive(Debug, Clone, PartialEq)]
pub enum Vector {
    Float(Vec<f32>),
    Float16(Vec<u8>),
    Int8(Vec<i8>),
    Bit(Vec<u8>),
}

impl Vector {
    /// Reads a vector; the error is the reference's text without a path. `None` is a value
    /// that is neither an array nor binary.
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java narrows numbers to float the same way")]
    pub fn read(value: &Bson) -> Option<Result<Self, String>> {
        match value {
            Bson::Array(items) => {
                let element = |item: &Bson| match item {
                    Bson::Int32(n) => Ok(*n as f32),
                    Bson::Int64(n) => Ok(*n as f32),
                    Bson::Double(n) => Ok(*n as f32),
                    other => Err(format!("Unsupported BsonValue type: {}", format!("{:?}", other.element_type()).to_shouty_snake_case())),
                };
                Some(items.iter().map(element).collect::<Result<_, _>>().map(Self::Float))
            }
            Bson::Binary(binary) => Some(Self::from_binary(binary)),
            _ => None,
        }
    }

    /// `BsonVectorParser.parse`: a type byte, a padding byte, then the elements.
    fn from_binary(binary: &Binary) -> Result<Self, String> {
        if binary.subtype != BinarySubtype::Vector {
            return Err(format!("BSON binary subtype should be vector(0x09) but got {}", u8::from(binary.subtype)));
        }
        let [kind, padding, data @ ..] = binary.bytes.as_slice() else {
            return Err(format!("Expected at least 2 bytes in BSON vector but got {}", binary.bytes.len()));
        };
        match (kind, padding & 0x07) {
            (0x10, 1..) => Err("The dimensions of binary vector should be a multiple of 8 and\nthe padding should be zero.\n".to_owned()),
            (0x03 | 0x25 | 0x27, 1..) => Err("Padding should be zero".to_owned()),
            (0x27, _) => {
                Ok(Self::Float(data.chunks_exact(4).filter_map(|bytes| Some(f32::from_le_bytes(bytes.try_into().ok()?))).collect()))
            }
            (0x25, _) => Ok(Self::Float16(data.to_vec())),
            (0x03, _) => Ok(Self::Int8(data.iter().map(|byte| i8::from_le_bytes([*byte])).collect())),
            (0x10, _) => Ok(Self::Bit(data.to_vec())),
            _ => Err("Unsupported vector subtype found".to_owned()),
        }
    }

    pub fn dimensions(&self) -> usize {
        match self {
            Self::Float(values) => values.len(),
            Self::Float16(bytes) => bytes.len() / 2,
            Self::Int8(values) => values.len(),
            Self::Bit(bytes) => bytes.len() * 8,
        }
    }

    pub fn is_zero(&self) -> bool {
        match self {
            Self::Float(values) => values.iter().all(|value| *value == 0.0),
            Self::Int8(values) => values.iter().all(|value| *value == 0),
            Self::Float16(bytes) | Self::Bit(bytes) => bytes.iter().all(|byte| *byte == 0),
        }
    }
}

/// `BsonVectorParser.encode`: the binary form that [`Vector::read`] reads.
impl From<&Vector> for Bson {
    fn from(vector: &Vector) -> Self {
        let (kind, data) = match vector {
            Vector::Float(values) => (0x27, values.iter().flat_map(|value| value.to_le_bytes()).collect()),
            Vector::Float16(bytes) => (0x25, bytes.clone()),
            Vector::Int8(values) => (0x03, values.iter().map(|value| value.cast_unsigned()).collect()),
            Vector::Bit(bytes) => (0x10, bytes.clone()),
        };
        Self::Binary(Binary { subtype: BinarySubtype::Vector, bytes: [vec![kind, 0], data].concat() })
    }
}

/// `VectorUtil.l2normalize`: scales to unit length unless the vector is zero or already unit.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Lucene divides by the norm narrowed to float")]
pub fn normalize(vector: &mut [f32]) {
    let squared = f64::from(kernels::simd::dot(vector, vector));
    if squared != 0.0 && (squared - 1.0).abs() > f64::from(1e-4_f32) {
        let norm = squared.sqrt() as f32;
        vector.iter_mut().for_each(|value| *value /= norm);
    }
}

#[cfg(test)]
mod tests {
    use bson::bson;
    use rstest::rstest;

    use super::*;

    fn binary(bytes: &[u8], subtype: BinarySubtype) -> Bson {
        Bson::Binary(Binary { subtype, bytes: bytes.to_vec() })
    }

    #[rstest]
    #[case(bson!([1, 2_i64, 0.5]), Vector::Float(vec![1.0, 2.0, 0.5]))]
    #[case(binary(&[0x27, 0, 0, 0, 0x80, 0x3f], BinarySubtype::Vector), Vector::Float(vec![1.0]))]
    #[case(binary(&[0x03, 0, 0xff, 1], BinarySubtype::Vector), Vector::Int8(vec![-1, 1]))]
    #[case(binary(&[0x10, 0, 0x80], BinarySubtype::Vector), Vector::Bit(vec![0x80]))]
    #[case(binary(&[0x25, 0, 0, 0x3c], BinarySubtype::Vector), Vector::Float16(vec![0, 0x3c]))]
    fn reads_every_form(#[case] value: Bson, #[case] vector: Vector) {
        assert_eq!(Vector::read(&value), Some(Ok(vector)));
    }

    #[rstest]
    #[case(bson!([1.0, "0"]), "Unsupported BsonValue type: STRING")]
    #[case(binary(&[1, 2], BinarySubtype::Generic), "BSON binary subtype should be vector(0x09) but got 0")]
    #[case(binary(&[0x10, 4, 0x80], BinarySubtype::Vector), "The dimensions of binary vector should be a multiple of 8 and\nthe padding should be zero.\n")]
    #[case(binary(&[0x27], BinarySubtype::Vector), "Expected at least 2 bytes in BSON vector but got 1")]
    fn rejects_with_the_reference_text(#[case] value: Bson, #[case] error: &str) {
        assert_eq!(Vector::read(&value), Some(Err(error.to_owned())));
    }

    #[test]
    fn normalizing_keeps_zero_and_unit_vectors() {
        let mut vectors = [vec![0.0, 0.0], vec![0.6, 0.8], vec![0.0, 3.0]];
        vectors.iter_mut().for_each(|vector| normalize(vector));
        assert_eq!(vectors, [vec![0.0, 0.0], vec![0.6, 0.8], vec![0.0, 1.0]]);
    }
}
