//! `StableTflSimilarity`: scores a term by how often it occurs and how rare terms of its length
//! are, without statistics of the index, so equal documents score equally on every shard.

use super::bm25;

pub const K1: f32 = 1.2;
pub const C: f32 = 0.917;
pub const M: f32 = 0.007_81;

/// The probability that a document of this length has a term of this length, and the rarity of
/// the term that follows from it.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java narrows the double to a float")]
pub fn rarity(term_length: f32, doc_length: f32) -> (f64, f32) {
    let present = 1.0 - (1.0 - f64::from(M) * 2_f64.powf(f64::from(-C * term_length))).powf(f64::from(doc_length));
    (present, (1.0 + (1.0 - present + 0.05) / (present + 0.05)).ln() as f32)
}

/// The length of a term in characters.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Java's int to float cast")]
pub fn term_length(term: &str) -> f32 {
    term.chars().count() as f32
}

/// The weight of terms that score as one, per norm a field can have.
pub fn weights<'t>(terms: impl Iterator<Item = &'t str> + Clone, boost: f32) -> Vec<f32> {
    (0..=u8::MAX).map(|norm| weight(terms.clone(), bm25::stored_length(norm), boost)).collect()
}

/// The weight of terms that score as one, in a field of this length.
pub fn weight<'t>(terms: impl Iterator<Item = &'t str>, doc_length: f32, boost: f32) -> f32 {
    boost * terms.map(|term| rarity(term_length(term), doc_length).1).sum::<f32>()
}

/// The score that a weight gives for a frequency.
pub fn score(weight: f32, freq: f32) -> f32 {
    weight - weight / (1.0 + freq / K1)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Scores of the Java class.
    #[rstest::rstest]
    #[case(&["apple"], 1.0, 2.0, 40, 1.788_111)]
    #[case(&["\u{e9}lan", "a"], 2.0, 1.0, 3, 5.386_403)]
    fn scores_equal_those_of_the_reference(
        #[case] terms: &[&str],
        #[case] boost: f32,
        #[case] freq: f32,
        #[case] length: u32,
        #[case] expected: f32,
    ) {
        let weight = weights(terms.iter().copied(), boost)[usize::from(bm25::encode_length(length))];
        assert_eq!(score(weight, freq), expected);
    }
}
