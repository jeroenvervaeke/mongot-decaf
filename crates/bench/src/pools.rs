//! Builds the generator [`Pools`] from the documents of a dataset snapshot: the term pool with
//! document frequencies, sampled texts, and sorted samples of numeric and date fields.

use std::collections::{BTreeMap, HashMap, HashSet};

use bson::{Bson, Document};
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde::Deserialize;

use crate::datasets::Vocabulary;
use crate::generate::{NumberColumn, Pools, Term};

/// Texts kept for phrases.
const TEXT_SAMPLE: usize = 10_000;
/// Values kept per numeric or date field.
const VALUE_SAMPLE: usize = 100_000;

/// Lucene's English stop words: the english analyzer drops them, so they are never pool terms.
const STOP_WORDS: [&str; 33] = [
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these",
    "they", "this", "to", "was", "will", "with",
];

/// Which fields of a dataset feed the pools.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolFields {
    /// The text field of terms and phrases.
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub numbers: Vec<String>,
    #[serde(default)]
    pub dates: Vec<String>,
}

/// Collects pool data one document at a time.
pub struct PoolBuilder {
    fields: PoolFields,
    rng: ChaCha8Rng,
    seen: u64,
    doc_freq: HashMap<String, u64>,
    texts: Vec<String>,
    numbers: BTreeMap<String, (bool, Reservoir<f64>)>,
    dates: BTreeMap<String, Reservoir<i64>>,
}

/// A uniform sample of a stream.
struct Reservoir<T> {
    seen: u64,
    items: Vec<T>,
}

impl PoolBuilder {
    pub fn new(fields: PoolFields, seed: u64) -> Self {
        Self {
            numbers: fields
                .numbers
                .iter()
                .map(|f| (f.clone(), (true, Reservoir::new())))
                .collect(),
            dates: fields
                .dates
                .iter()
                .map(|f| (f.clone(), Reservoir::new()))
                .collect(),
            fields,
            rng: ChaCha8Rng::seed_from_u64(seed),
            seen: 0,
            doc_freq: HashMap::new(),
            texts: Vec::new(),
        }
    }

    pub fn add(&mut self, document: &Document) {
        self.seen += 1;
        if let Some(text) = self
            .fields
            .text
            .as_ref()
            .and_then(|f| document.get_str(f).ok())
        {
            for term in terms(text) {
                *self.doc_freq.entry(term).or_default() += 1;
            }
            let slot = reservoir_slot(&mut self.rng, self.seen, TEXT_SAMPLE);
            store(&mut self.texts, slot, text.to_owned());
        }
        for (field, (integers, reservoir)) in &mut self.numbers {
            let value = match document.get(field) {
                Some(Bson::Int32(v)) => Some(f64::from(*v)),
                Some(Bson::Int64(v)) => Some(i64_to_f64(*v)),
                Some(Bson::Double(v)) => {
                    *integers = false;
                    Some(*v)
                }
                _other => None,
            };
            if let Some(value) = value {
                reservoir.add(&mut self.rng, value);
            }
        }
        for (field, reservoir) in &mut self.dates {
            if let Ok(date) = document.get_datetime(field) {
                reservoir.add(&mut self.rng, date.timestamp_millis());
            }
        }
    }

    /// The pools, with `vocabulary.terms` terms drawn with the seed among those with at least
    /// `vocabulary.minDocFreq` documents.
    pub fn finish(mut self, vocabulary: Option<Vocabulary>, vectors: Vec<Vec<f64>>) -> Pools {
        let terms = match vocabulary {
            None => Vec::new(),
            Some(v) => {
                let mut eligible: Vec<Term> = self
                    .doc_freq
                    .into_iter()
                    .filter(|(_, n)| *n >= v.min_doc_freq)
                    .map(|(text, doc_freq)| Term { text, doc_freq })
                    .collect();
                eligible.sort_by(|a, b| a.text.cmp(&b.text));
                eligible.shuffle(&mut self.rng);
                eligible.truncate(v.terms);
                eligible.sort_by(|a, b| b.doc_freq.cmp(&a.doc_freq).then(a.text.cmp(&b.text)));
                eligible
            }
        };
        Pools {
            terms,
            texts: self.texts,
            numbers: self
                .numbers
                .into_iter()
                .map(|(field, (integers, r))| {
                    let mut sorted = r.items;
                    sorted.sort_by(f64::total_cmp);
                    (field, NumberColumn { integers, sorted })
                })
                .collect(),
            dates: self
                .dates
                .into_iter()
                .map(|(field, r)| {
                    let mut sorted = r.items;
                    sorted.sort_unstable();
                    (field, sorted)
                })
                .collect(),
            vectors,
        }
    }
}

impl<T> Reservoir<T> {
    fn new() -> Self {
        Self {
            seen: 0,
            items: Vec::new(),
        }
    }

    fn add(&mut self, rng: &mut ChaCha8Rng, item: T) {
        self.seen += 1;
        let slot = reservoir_slot(rng, self.seen, VALUE_SAMPLE);
        store(&mut self.items, slot, item);
    }
}

/// Where the `seen`-th item goes in a reservoir of `size`: appended, replacing one, or dropped.
enum Slot {
    Append,
    Replace(usize),
    Drop,
}

fn reservoir_slot(rng: &mut ChaCha8Rng, seen: u64, size: usize) -> Slot {
    let size_u64 = u64::try_from(size).unwrap_or(u64::MAX);
    if seen <= size_u64 {
        return Slot::Append;
    }
    let pick = rng.random_range(0..seen);
    match usize::try_from(pick) {
        Ok(i) if i < size => Slot::Replace(i),
        Ok(_) | Err(_) => Slot::Drop,
    }
}

fn store<T>(items: &mut Vec<T>, slot: Slot, item: T) {
    match slot {
        Slot::Append => items.push(item),
        Slot::Replace(i) => {
            if let Some(old) = items.get_mut(i) {
                *old = item;
            }
        }
        Slot::Drop => {}
    }
}

/// The distinct lowercase terms of a text, without stop words and single characters.
fn terms(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() > 1)
        .map(str::to_lowercase)
        .filter(|t| !STOP_WORDS.contains(&t.as_str()))
        .collect()
}

/// Field values are far below 2^53 in magnitude; the string round trip keeps every bit that
/// matters for a quantile and avoids a lossy cast.
fn i64_to_f64(v: i64) -> f64 {
    v.to_string().parse().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn fields() -> PoolFields {
        PoolFields {
            text: Some("body".into()),
            numbers: vec!["year".into()],
            dates: vec!["d".into()],
        }
    }

    #[test]
    fn counts_document_frequency_once_per_document_without_stop_words() {
        let mut b = PoolBuilder::new(fields(), 1);
        b.add(&doc! { "body": "The cat and the cat" });
        b.add(&doc! { "body": "a cat, a dog" });
        let pools = b.finish(
            Some(Vocabulary {
                min_doc_freq: 1,
                terms: 10,
            }),
            Vec::new(),
        );
        assert_eq!(
            pools.terms,
            vec![
                Term {
                    text: "cat".into(),
                    doc_freq: 2
                },
                Term {
                    text: "dog".into(),
                    doc_freq: 1
                }
            ]
        );
    }

    #[test]
    fn the_vocabulary_keeps_frequent_terms_up_to_its_size() {
        let mut b = PoolBuilder::new(fields(), 1);
        for i in 0..50 {
            b.add(&doc! { "body": format!("common w{i}") });
        }
        let pools = b.finish(
            Some(Vocabulary {
                min_doc_freq: 2,
                terms: 10,
            }),
            Vec::new(),
        );
        assert_eq!(
            pools.terms,
            vec![Term {
                text: "common".into(),
                doc_freq: 50
            }]
        );
    }

    #[test]
    fn numbers_and_dates_are_sorted_and_integers_stay_integers() {
        let mut b = PoolBuilder::new(fields(), 1);
        for y in [2001, 1999, 2010] {
            b.add(&doc! { "year": y, "d": bson::DateTime::from_millis(i64::from(y)) });
        }
        let pools = b.finish(None, Vec::new());
        assert_eq!(pools.numbers["year"].sorted, vec![1999.0, 2001.0, 2010.0]);
        assert!(pools.numbers["year"].integers);
        assert_eq!(pools.dates["d"], vec![1999, 2001, 2010]);
    }

    #[test]
    fn samples_are_bounded() {
        let mut b = PoolBuilder::new(fields(), 1);
        for i in 0..(TEXT_SAMPLE + 500) {
            b.add(&doc! { "body": format!("t{i}") });
        }
        assert_eq!(b.finish(None, Vec::new()).texts.len(), TEXT_SAMPLE);
    }
}
