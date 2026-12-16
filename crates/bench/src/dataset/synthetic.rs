//! `synthetic-crud`: generated documents of about 2 KB, as `datasets.yaml` describes them.

use bson::{Bson, Document, doc, oid::ObjectId};
use rand::distr::Distribution;
use rand::distr::weighted::WeightedIndex;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

/// Words in the vocabulary.
const VOCABULARY: usize = 50_000;
/// The Zipf exponent of word frequencies.
const ZIPF_S: f64 = 1.0;
/// Dates fall between 2000-01-01 and 2025-12-31.
const FIRST_DATE_MS: i64 = 946_684_800_000;
const LAST_DATE_MS: i64 = 1_767_139_200_000;

const CONSONANTS: [&str; 20] = [
    "b", "c", "d", "f", "g", "h", "j", "k", "l", "m", "n", "p", "r", "s", "t", "v", "w", "x", "y",
    "z",
];
const VOWELS: [&str; 5] = ["a", "e", "i", "o", "u"];

/// Generates documents from a seed, the same sequence every time.
pub struct Synthetic {
    rng: ChaCha8Rng,
    words: Vec<String>,
    zipf: WeightedIndex<f64>,
}

/// The vocabulary weights are positive, so this cannot happen; it is a type, not a panic.
#[derive(Debug, thiserror::Error)]
#[error("cannot build the word distribution: {0}")]
pub struct VocabularyError(rand::distr::weighted::Error);

impl Synthetic {
    pub fn new(seed: u64) -> Result<Self, VocabularyError> {
        let words = (0..VOCABULARY).map(word).collect();
        let zipf = WeightedIndex::new(
            (1..=VOCABULARY)
                .map(|rank| 1.0 / f64::from(u32::try_from(rank).unwrap_or(u32::MAX)).powf(ZIPF_S)),
        )
        .map_err(VocabularyError)?;
        Ok(Self {
            rng: ChaCha8Rng::seed_from_u64(seed),
            words,
            zipf,
        })
    }

    /// The next document.
    pub fn document(&mut self) -> Document {
        let mut id = [0_u8; 12];
        self.rng.fill(&mut id);
        let mut document = doc! { "_id": ObjectId::from_bytes(id) };
        for field in ["s1", "s2", "s3", "s4", "s5"] {
            document.insert(field, self.text());
        }
        for field in ["n1", "n2", "n3"] {
            document.insert(field, self.rng.random_range(0.0..1_000_000.0));
        }
        document.insert(
            "d1",
            bson::DateTime::from_millis(self.rng.random_range(FIRST_DATE_MS..=LAST_DATE_MS)),
        );
        let items: Vec<Bson> = (0..self.rng.random_range(3..=10))
            .map(|_| {
                Bson::Document(doc! {
                    "k": self.one_word(),
                    "v": self.rng.random_range(0..1000_i32),
                })
            })
            .collect();
        document.insert("items", items);
        document
    }

    /// A string of 20 to 200 words, for inserts and for the updated field.
    pub fn text(&mut self) -> String {
        let count = self.rng.random_range(20..=200);
        let words: Vec<String> = (0..count).map(|_| self.one_word()).collect();
        words.join(" ")
    }

    /// A number below `n`, from the same stream, for picking documents to update or delete.
    pub fn below(&mut self, n: usize) -> usize {
        self.rng.random_range(0..n.max(1))
    }

    fn one_word(&mut self) -> String {
        let rank = self.zipf.sample(&mut self.rng);
        self.words.get(rank).cloned().unwrap_or_default()
    }
}

impl crate::load::WriteSource for Synthetic {
    fn document(&mut self) -> Document {
        let mut document = Synthetic::document(self);
        document.remove("_id");
        document
    }

    fn update(&mut self) -> Document {
        doc! { "s1": self.text() }
    }
}

/// The word of a rank: syllables of a consonant and a vowel, in base 100.
fn word(rank: usize) -> String {
    let mut n = rank + 1;
    let mut out = String::new();
    while n > 0 {
        let syllable = n % 100;
        out.push_str(CONSONANTS.get(syllable / 5).copied().unwrap_or("q"));
        out.push_str(VOWELS.get(syllable % 5).copied().unwrap_or("o"));
        n /= 100;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_seed_gives_the_same_documents() {
        let mut a = Synthetic::new(2).unwrap();
        let mut b = Synthetic::new(2).unwrap();
        for _ in 0..10 {
            assert_eq!(a.document(), b.document());
        }
    }

    #[test]
    fn documents_have_the_described_shape_and_size() {
        let mut g = Synthetic::new(2).unwrap();
        let docs: Vec<Document> = (0..200).map(|_| g.document()).collect();
        let bytes: usize = docs.iter().map(|d| d.to_vec().unwrap().len()).sum();
        let average = bytes / docs.len();
        assert!((1_500..4_500).contains(&average), "average {average} bytes");
        let d = &docs[0];
        assert!(d.get_object_id("_id").is_ok());
        assert!(d.get_f64("n3").is_ok() && d.get_datetime("d1").is_ok());
        let items = d.get_array("items").unwrap().len();
        assert!((3..=10).contains(&items));
        let words = d.get_str("s1").unwrap().split(' ').count();
        assert!((20..=200).contains(&words));
    }

    #[test]
    fn words_are_distinct() {
        let words: std::collections::HashSet<String> = (0..VOCABULARY).map(word).collect();
        assert_eq!(words.len(), VOCABULARY);
    }
}
