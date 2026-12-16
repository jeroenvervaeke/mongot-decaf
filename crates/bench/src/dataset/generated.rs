//! The fields the harness adds to source rows, drawn with the dataset seed in row order, as
//! `datasets.yaml` describes them.

use bson::{Document, doc};
use rand::distr::Distribution;
use rand::distr::weighted::WeightedIndex;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

/// Categories c01 to c50.
const CATEGORIES: usize = 50;
/// The Zipf exponent of categories.
const CATEGORY_ZIPF_S: f64 = 1.1;
/// 1990-01-01 and 2025-12-31 in milliseconds.
const FIRST_DAY_MS: i64 = 631_152_000_000;
const LAST_DAY_MS: i64 = 1_767_139_200_000;
/// Filter buckets 0 to 999.
const BUCKETS: i32 = 1000;

/// Which generated fields a dataset gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fields {
    /// category, year, published and rating.
    Text,
    /// bucket.
    Vector,
    None,
}

/// Draws generated fields in row order.
pub struct Generated {
    fields: Fields,
    rng: ChaCha8Rng,
    categories: Option<WeightedIndex<f64>>,
}

impl Generated {
    pub fn new(fields: Fields, seed: u64) -> Self {
        let categories = WeightedIndex::new((1..=CATEGORIES).map(|rank| {
            1.0 / f64::from(u32::try_from(rank).unwrap_or(u32::MAX)).powf(CATEGORY_ZIPF_S)
        }))
        .ok();
        Self {
            fields,
            rng: ChaCha8Rng::seed_from_u64(seed),
            categories,
        }
    }

    /// Adds the generated fields to one row.
    pub fn add(&mut self, document: &mut Document) {
        match self.fields {
            Fields::Text => {
                let category = self
                    .categories
                    .as_ref()
                    .map_or(0, |c| c.sample(&mut self.rng));
                document.extend(doc! {
                    "category": format!("c{:02}", category + 1),
                    "year": self.rng.random_range(1990..=2025_i32),
                    "published": bson::DateTime::from_millis(self.rng.random_range(FIRST_DAY_MS..=LAST_DAY_MS)),
                    "rating": self.rng.random_range(0.0..=5.0_f64),
                });
            }
            Fields::Vector => {
                document.insert("bucket", self.rng.random_range(0..BUCKETS));
            }
            Fields::None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_fields_follow_the_description() {
        let mut g = Generated::new(Fields::Text, 1);
        let mut c01 = 0;
        for _ in 0..2000 {
            let mut d = Document::new();
            g.add(&mut d);
            let year = d.get_i32("year").unwrap();
            assert!((1990..=2025).contains(&year));
            let rating = d.get_f64("rating").unwrap();
            assert!((0.0..=5.0).contains(&rating));
            let category = d.get_str("category").unwrap().to_owned();
            assert!(category.len() == 3 && category.starts_with('c'));
            c01 += usize::from(category == "c01");
        }
        assert!(
            c01 > 300,
            "c01 should be the most common category, drawn {c01} times"
        );
    }

    #[test]
    fn buckets_are_uniform_from_0_to_999() {
        let mut g = Generated::new(Fields::Vector, 3);
        let below_50 = (0..20_000)
            .filter(|_| {
                let mut d = Document::new();
                g.add(&mut d);
                d.get_i32("bucket").unwrap() < 50
            })
            .count();
        assert!(
            (800..1200).contains(&below_50),
            "{below_50} of 20000 below 50"
        );
    }

    #[test]
    fn the_same_seed_gives_the_same_fields() {
        let draw = || {
            let mut g = Generated::new(Fields::Text, 9);
            let mut d = Document::new();
            g.add(&mut d);
            d
        };
        assert_eq!(draw(), draw());
    }
}
