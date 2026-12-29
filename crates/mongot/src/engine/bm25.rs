//! Scores of terms, float operation for float operation as Lucene does them, so scores are
//! identical.

use super::{Similarity, stable_tfl};

pub const K1: f32 = 1.2;
pub const B: f32 = 0.75;
/// `SmallFloat`: lengths below this are stored exactly in the norm byte.
const FREE_VALUES: u32 = 24;

/// `SmallFloat.intToByte4`: the lossy one-byte encoding of a field length.
pub fn encode_length(length: u32) -> u8 {
    if length < FREE_VALUES {
        return u8::try_from(length).unwrap_or(u8::MAX);
    }
    let value = length - FREE_VALUES;
    let bits = u32::BITS - value.leading_zeros();
    let encoded = if bits < 4 { value } else { ((value >> (bits - 4)) & 0x07) | ((bits - 3) << 3) };
    u8::try_from(FREE_VALUES + encoded).unwrap_or(u8::MAX)
}

/// `SmallFloat.byte4ToInt`.
pub fn decode_length(norm: u8) -> u32 {
    let value = u32::from(norm);
    if value < FREE_VALUES {
        return value;
    }
    let encoded = value - FREE_VALUES;
    let bits = encoded & 0x07;
    let decoded = match (encoded >> 3).checked_sub(1) {
        None => bits,
        Some(shift) => (bits | 0x08) << shift,
    };
    FREE_VALUES + decoded
}

/// The length of a field as its norm keeps it.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "as in Lucene's LENGTH_TABLE")]
pub fn stored_length(norm: u8) -> f32 {
    decode_length(norm) as f32
}

/// Computes the score of a document from the frequency of a term, phrase or synonym set in a
/// field and the norm of the field (`SimScorer`).
#[derive(Debug)]
pub struct Scorer {
    /// The limit a score approaches as the frequency grows.
    pub weight: f32,
    formula: Formula,
}

#[derive(Debug)]
enum Formula {
    /// What a frequency is multiplied by, per norm.
    Bm25(Vec<f32>),
    /// The weight per norm.
    StableTfl(Vec<f32>),
    /// The frequency is the score.
    Frequency,
}

impl Scorer {
    /// `doc_count` is the number of documents that have the field, `sum_total_term_freq` the
    /// number of tokens of the field over all documents, and `terms` are the terms scored
    /// together, each with the number of documents that contain it.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::as_conversions,
        reason = "Lucene computes these in double and narrows to float"
    )]
    pub fn new(similarity: Similarity, (doc_count, sum_total_term_freq): (usize, u64), terms: &[(&str, usize)], boost: f32) -> Self {
        if similarity == Similarity::Boolean {
            return Self { weight: boost, formula: Formula::Bm25(vec![f32::INFINITY; 256]) };
        }
        if similarity == Similarity::StableTfl {
            let weights = stable_tfl::weights(terms.iter().map(|(term, _)| *term), boost);
            return Self { weight: weights.iter().copied().fold(0.0, f32::max), formula: Formula::StableTfl(weights) };
        }
        let doc_count = doc_count as f64;
        // Each term's idf is a float; several are summed in double and narrowed again.
        let idf = |(_, doc_freq): &(&str, usize)| {
            let doc_freq = *doc_freq as f64;
            f64::from((1.0 + (doc_count - doc_freq + 0.5) / (doc_freq + 0.5)).ln() as f32)
        };
        let weight = boost * terms.iter().map(idf).sum::<f64>() as f32;
        let avgdl = (sum_total_term_freq as f64 / doc_count) as f32;
        let inverse = |norm| 1.0 / (K1 * ((1.0 - B) + B * stored_length(norm) / avgdl));
        Self { weight, formula: Formula::Bm25((0..=u8::MAX).map(inverse).collect()) }
    }

    /// Gives the frequency itself, to explain a score.
    pub fn frequency() -> Self {
        Self { weight: f32::INFINITY, formula: Formula::Frequency }
    }

    /// Grows with the frequency and shrinks with the norm.
    pub fn score(&self, freq: f32, norm: u8) -> f32 {
        let of_norm = |values: &[f32]| values.get(usize::from(norm)).copied().unwrap_or_default();
        match &self.formula {
            Formula::Bm25(inverses) => self.weight - self.weight / (1.0 + freq * of_norm(inverses)),
            Formula::StableTfl(weights) => stable_tfl::score(of_norm(weights), freq),
            Formula::Frequency => freq,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case(0, 0)]
    #[case(23, 23)]
    #[case(24, 24)]
    #[case(31, 31)]
    #[case(32, 32)]
    #[case(40, 40)]
    #[case(41, 40)]
    #[case(1000, 984)]
    fn lengths_round_down_to_what_one_byte_holds(#[case] length: u32, #[case] stored: u32) {
        assert_eq!(decode_length(encode_length(length)), stored);
    }

    #[test]
    fn encoding_is_monotonic_up_to_the_last_byte() {
        assert_eq!(encode_length(u32::MAX), 255);
        assert!((1..5000).all(|l| encode_length(l) >= encode_length(l - 1)));
    }
}
