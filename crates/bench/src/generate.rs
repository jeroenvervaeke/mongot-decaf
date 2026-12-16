//! Fills `$gen` and `$dataset` values of query templates from a seeded generator, so both rounds
//! of a pair send the same queries.

use std::collections::BTreeMap;

use bson::{Bson, Document};
use rand::Rng;
use rand::distr::Distribution;
use rand::distr::weighted::WeightedIndex;
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};

use crate::datasets::{Dataset, MissingProperty};
use crate::query::{GenSpec, Quantiles, QueryTemplate};

/// What the generators draw from, computed once per dataset snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pools {
    /// The `vocabulary` terms with their document frequency.
    pub terms: Vec<Term>,
    /// Texts of sampled documents, for phrases.
    pub texts: Vec<String>,
    /// Sorted values of numeric fields, by field.
    pub numbers: BTreeMap<String, NumberColumn>,
    /// Sorted dates of date fields in milliseconds, by field.
    pub dates: BTreeMap<String, Vec<i64>>,
    /// The held-out query vectors.
    pub vectors: Vec<Vec<f64>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Term {
    pub text: String,
    pub doc_freq: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NumberColumn {
    /// Whether the field holds integers, so a generated value is an integer too.
    pub integers: bool,
    pub sorted: Vec<f64>,
}

/// The pagination walks of one binary: per pool term, the `searchAfter` token of each page.
#[derive(Debug, Clone, Default)]
pub struct Walks {
    pub walks: Vec<Walk>,
}

#[derive(Debug, Clone)]
pub struct Walk {
    pub term: String,
    pub tokens: BTreeMap<usize, String>,
}

/// A template that cannot be filled from the pools.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum FillError {
    #[error("the term pool is empty")]
    NoTerms,
    #[error("no pool term has between {0} and {1} hits")]
    NoTermWithHits(u64, u64),
    #[error("no sampled text has {0} words")]
    NoPhrase(usize),
    #[error("no pool term has {0} characters")]
    NoPrefix(usize),
    #[error("no values for field {0}")]
    NoValues(String),
    #[error("the query vector set is empty")]
    NoVectors,
    #[error("choice has no values")]
    EmptyChoice,
    #[error("no pagination walk has page {0}")]
    NoWalk(usize),
    #[error(transparent)]
    Dataset(#[from] MissingProperty),
    #[error("a generator in a document key position")]
    NotADocument,
}

/// Fills templates for one stream of requests.
pub struct Generator<'a> {
    pools: &'a Pools,
    dataset: &'a Dataset,
    walks: &'a Walks,
    term_weights: Option<WeightedIndex<u64>>,
    next_vector: usize,
    last_vector: Option<usize>,
}

/// Values bound for one request: the walk that `searchAfter` and `term` share, or a term given
/// by the caller.
#[derive(Default)]
struct Bound<'w> {
    walk: Option<&'w Walk>,
    term: Option<&'w str>,
}

impl<'a> Generator<'a> {
    pub fn new(pools: &'a Pools, dataset: &'a Dataset, walks: &'a Walks) -> Self {
        let term_weights = WeightedIndex::new(pools.terms.iter().map(|t| t.doc_freq.max(1))).ok();
        Self {
            pools,
            dataset,
            walks,
            term_weights,
            next_vector: 0,
            last_vector: None,
        }
    }

    /// Fills a template into a document.
    pub fn document(
        &mut self,
        template: &QueryTemplate,
        rng: &mut ChaCha8Rng,
    ) -> Result<Document, FillError> {
        let Bson::Document(document) = self.fill(template, rng)? else {
            return Err(FillError::NotADocument);
        };
        Ok(document)
    }

    /// The index in the query set of the vector the last fill used, if it used one.
    pub fn last_vector(&self) -> Option<usize> {
        self.last_vector
    }

    /// Fills a template. A template with `searchAfter` picks a walk first, and `term` in the
    /// same template is that walk's term.
    pub fn fill(
        &mut self,
        template: &QueryTemplate,
        rng: &mut ChaCha8Rng,
    ) -> Result<Bson, FillError> {
        self.last_vector = None;
        let mut bound = Bound::default();
        let page = deepest_page(template);
        if let Some(page) = page {
            let walks: Vec<&Walk> = self
                .walks
                .walks
                .iter()
                .filter(|w| w.tokens.contains_key(&page))
                .collect();
            if walks.is_empty() {
                return Err(FillError::NoWalk(page));
            }
            bound.walk = walks.get(rng.random_range(0..walks.len())).copied();
        }
        self.fill_bound(template, rng, &bound)
    }

    /// Fills a template with `term` for every `$gen: term`, leaving out `searchAfter`, as the
    /// pagination walks need it.
    pub fn fill_for_term(
        &mut self,
        template: &QueryTemplate,
        term: &str,
        rng: &mut ChaCha8Rng,
    ) -> Result<Document, FillError> {
        let QueryTemplate::Document(entries) = template else {
            return Err(FillError::NotADocument);
        };
        let without = QueryTemplate::Document(
            entries
                .iter()
                .filter(|(k, _)| k != "searchAfter")
                .cloned()
                .collect(),
        );
        let bound = Bound {
            walk: None,
            term: Some(term),
        };
        let Bson::Document(document) = self.fill_bound(&without, rng, &bound)? else {
            return Err(FillError::NotADocument);
        };
        Ok(document)
    }

    fn fill_bound(
        &mut self,
        template: &QueryTemplate,
        rng: &mut ChaCha8Rng,
        bound: &Bound<'_>,
    ) -> Result<Bson, FillError> {
        match template {
            QueryTemplate::Scalar(value) => Ok(value.clone()),
            QueryTemplate::Dataset(key) => Ok(self.dataset.property(key)?),
            QueryTemplate::Array(items) => items
                .iter()
                .map(|t| self.fill_bound(t, rng, bound))
                .collect::<Result<Vec<_>, _>>()
                .map(Bson::Array),
            QueryTemplate::Document(entries) => {
                let mut document = Document::new();
                for (key, value) in entries {
                    document.insert(key.clone(), self.fill_bound(value, rng, bound)?);
                }
                Ok(Bson::Document(document))
            }
            QueryTemplate::Gen(spec) => self.generate(spec, rng, bound),
        }
    }

    fn generate(
        &mut self,
        spec: &GenSpec,
        rng: &mut ChaCha8Rng,
        bound: &Bound<'_>,
    ) -> Result<Bson, FillError> {
        match spec {
            GenSpec::Term => match (bound.walk, bound.term) {
                (Some(walk), _) => Ok(Bson::String(walk.term.clone())),
                (None, Some(term)) => Ok(Bson::String(term.to_owned())),
                (None, None) => self.term(rng).map(|t| Bson::String(t.text.clone())),
            },
            GenSpec::RareTerm => self.rare_term(rng),
            GenSpec::TermHits { lo, hi } => self.term_with_hits(*lo, *hi, rng),
            GenSpec::Phrase { words } => self.phrase(*words, rng),
            GenSpec::Prefix { len } => self.prefix(*len, rng),
            GenSpec::Number { field, quantiles } => self.number(field, *quantiles, rng),
            GenSpec::Date { field, quantiles } => self.date(field, *quantiles, rng),
            GenSpec::Vector => self.vector(),
            GenSpec::Choice(values) => values
                .get(rng.random_range(0..values.len().max(1)))
                .cloned()
                .ok_or(FillError::EmptyChoice),
            GenSpec::SearchAfter { page } => bound
                .walk
                .and_then(|w| w.tokens.get(page))
                .map(|token| Bson::String(token.clone()))
                .ok_or(FillError::NoWalk(*page)),
        }
    }

    fn term(&self, rng: &mut ChaCha8Rng) -> Result<&'a Term, FillError> {
        let weights = self.term_weights.as_ref().ok_or(FillError::NoTerms)?;
        self.pools
            .terms
            .get(weights.sample(rng))
            .ok_or(FillError::NoTerms)
    }

    /// A uniform term from the lowest 10% of the pool by document frequency.
    fn rare_term(&self, rng: &mut ChaCha8Rng) -> Result<Bson, FillError> {
        let mut by_freq: Vec<&Term> = self.pools.terms.iter().collect();
        by_freq.sort_by_key(|t| t.doc_freq);
        let tenth = by_freq.len().div_ceil(10);
        let rare = by_freq.get(..tenth).unwrap_or_default();
        pick(rare, rng)
            .map(|t| Bson::String(t.text.clone()))
            .ok_or(FillError::NoTerms)
    }

    fn term_with_hits(&self, lo: u64, hi: u64, rng: &mut ChaCha8Rng) -> Result<Bson, FillError> {
        let matching: Vec<&Term> = self
            .pools
            .terms
            .iter()
            .filter(|t| (lo..=hi).contains(&t.doc_freq))
            .collect();
        pick(&matching, rng)
            .map(|t| Bson::String(t.text.clone()))
            .ok_or(FillError::NoTermWithHits(lo, hi))
    }

    fn phrase(&self, words: usize, rng: &mut ChaCha8Rng) -> Result<Bson, FillError> {
        let long: Vec<Vec<&str>> = self
            .pools
            .texts
            .iter()
            .map(|t| t.split_whitespace().collect::<Vec<_>>())
            .filter(|w| w.len() >= words)
            .collect();
        let text = pick(&long, rng).ok_or(FillError::NoPhrase(words))?;
        let start = rng.random_range(0..=text.len() - words);
        let phrase = text.get(start..start + words).unwrap_or_default();
        Ok(Bson::String(phrase.join(" ")))
    }

    fn prefix(&self, len: usize, rng: &mut ChaCha8Rng) -> Result<Bson, FillError> {
        let long: Vec<&Term> = self
            .pools
            .terms
            .iter()
            .filter(|t| t.text.chars().count() >= len)
            .collect();
        let term = pick(&long, rng).ok_or(FillError::NoPrefix(len))?;
        Ok(Bson::String(term.text.chars().take(len).collect()))
    }

    fn number(
        &self,
        field: &str,
        quantiles: Quantiles,
        rng: &mut ChaCha8Rng,
    ) -> Result<Bson, FillError> {
        let column = self
            .pools
            .numbers
            .get(field)
            .ok_or_else(|| FillError::NoValues(field.to_owned()))?;
        let value = *at_quantile(&column.sorted, quantiles, rng)
            .ok_or_else(|| FillError::NoValues(field.to_owned()))?;
        if column.integers {
            Ok(Bson::Int64(integer(value)))
        } else {
            Ok(Bson::Double(value))
        }
    }

    fn date(
        &self,
        field: &str,
        quantiles: Quantiles,
        rng: &mut ChaCha8Rng,
    ) -> Result<Bson, FillError> {
        let column = self
            .pools
            .dates
            .get(field)
            .ok_or_else(|| FillError::NoValues(field.to_owned()))?;
        at_quantile(column, quantiles, rng)
            .map(|millis| Bson::DateTime(bson::DateTime::from_millis(*millis)))
            .ok_or_else(|| FillError::NoValues(field.to_owned()))
    }

    /// The query vectors in turn, so each is used equally often.
    fn vector(&mut self) -> Result<Bson, FillError> {
        let count = self.pools.vectors.len();
        let index = self.next_vector % count.max(1);
        let vector = self.pools.vectors.get(index).ok_or(FillError::NoVectors)?;
        self.last_vector = Some(index);
        self.next_vector += 1;
        Ok(Bson::Array(
            vector.iter().map(|x| Bson::Double(*x)).collect(),
        ))
    }
}

/// The deepest `searchAfter` page in a template.
pub fn deepest_page(template: &QueryTemplate) -> Option<usize> {
    match template {
        QueryTemplate::Gen(GenSpec::SearchAfter { page }) => Some(*page),
        QueryTemplate::Document(entries) => {
            entries.iter().filter_map(|(_, t)| deepest_page(t)).max()
        }
        QueryTemplate::Array(items) => items.iter().filter_map(deepest_page).max(),
        QueryTemplate::Gen(_) | QueryTemplate::Scalar(_) | QueryTemplate::Dataset(_) => None,
    }
}

fn pick<'t, T>(items: &'t [T], rng: &mut ChaCha8Rng) -> Option<&'t T> {
    if items.is_empty() {
        return None;
    }
    items.get(rng.random_range(0..items.len()))
}

/// A uniform quantile between the bounds, then the value at that rank.
fn at_quantile<'v, T>(
    sorted: &'v [T],
    quantiles: Quantiles,
    rng: &mut ChaCha8Rng,
) -> Option<&'v T> {
    let last = sorted.len().checked_sub(1)?;
    let q = rng.random_range(quantiles.lo()..=quantiles.hi());
    let rank = (q * f64::from(u32::try_from(last).unwrap_or(u32::MAX))).round();
    sorted.get(index(rank))
}

/// A non-negative rounded value as an index; the caller bounds it by the length.
fn index(value: f64) -> usize {
    format!("{value:.0}").parse().unwrap_or(0)
}

fn integer(value: f64) -> i64 {
    format!("{:.0}", value.round()).parse().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;

    use super::*;

    fn pools() -> Pools {
        Pools {
            terms: vec![
                Term {
                    text: "common".into(),
                    doc_freq: 5000,
                },
                Term {
                    text: "middle".into(),
                    doc_freq: 500,
                },
                Term {
                    text: "rare".into(),
                    doc_freq: 1,
                },
            ],
            texts: vec!["one two three four".into(), "short".into()],
            numbers: BTreeMap::from([(
                "year".into(),
                NumberColumn {
                    integers: true,
                    sorted: (1990..=2025).map(f64::from).collect(),
                },
            )]),
            dates: BTreeMap::from([("published".into(), vec![0, 1000, 2000, 3000])]),
            vectors: vec![vec![0.5, -1.0], vec![2.0, 0.0]],
        }
    }

    fn dataset() -> Dataset {
        serde_norway::from_str("{ vectorField: emb, dimensions: 2 }").unwrap()
    }

    fn template(yaml: &str) -> QueryTemplate {
        QueryTemplate::parse(&serde_norway::from_str(yaml).unwrap()).unwrap()
    }

    fn fill_with_seed(yaml: &str, seed: u64) -> Result<Bson, FillError> {
        let (pools, dataset, walks) = (pools(), dataset(), Walks::default());
        let mut generator = Generator::new(&pools, &dataset, &walks);
        generator.fill(&template(yaml), &mut ChaCha8Rng::seed_from_u64(seed))
    }

    #[test]
    fn the_same_seed_gives_the_same_queries() {
        let yaml = "{ text: { query: { $gen: term } }, n: { $gen: { phrase: { words: 2 } } } }";
        let a: Vec<Bson> = (0..20).map(|s| fill_with_seed(yaml, s).unwrap()).collect();
        let b: Vec<Bson> = (0..20).map(|s| fill_with_seed(yaml, s).unwrap()).collect();
        assert_eq!(a, b);
        assert!(
            a.iter().any(|q| q != &a[0]),
            "different seeds should differ"
        );
    }

    #[test]
    fn terms_are_weighted_by_document_frequency() {
        let common = (0..1000)
            .filter(|s| {
                fill_with_seed("{ $gen: term }", *s).unwrap() == Bson::String("common".into())
            })
            .count();
        assert!(common > 850, "common drawn {common} times out of 1000");
    }

    #[rstest::rstest]
    #[case("{ $gen: { term: { rare: true } } }", Bson::String("rare".into()))]
    #[case("{ $gen: { term: { hits: [100, 1000] } } }", Bson::String("middle".into()))]
    #[case("{ $gen: { prefix: { len: 5 } } }", Bson::String("commo".into()))]
    #[case(
        "{ $gen: { number: { field: year, quantile: [1.0, 1.0] } } }",
        Bson::Int64(2025)
    )]
    #[case(
        "{ $gen: { date: { field: published, quantile: [0.0, 0.0] } } }",
        Bson::DateTime(bson::DateTime::from_millis(0))
    )]
    #[case("{ $dataset: dimensions }", Bson::Int64(2))]
    fn fills_each_generator(#[case] yaml: &str, #[case] expected: Bson) {
        let prefix_seed = (0..100).find(|s| fill_with_seed(yaml, *s).unwrap() == expected);
        assert!(prefix_seed.is_some(), "{yaml} never gave {expected}");
    }

    #[test]
    fn phrases_are_consecutive_words_of_a_long_enough_text() {
        for seed in 0..50 {
            let Bson::String(phrase) =
                fill_with_seed("{ $gen: { phrase: { words: 3 } } }", seed).unwrap()
            else {
                panic!("not a string")
            };
            assert!(
                ["one two three", "two three four"].contains(&phrase.as_str()),
                "{phrase}"
            );
        }
    }

    #[test]
    fn vectors_come_in_turn() {
        let (pools, dataset, walks) = (pools(), dataset(), Walks::default());
        let mut generator = Generator::new(&pools, &dataset, &walks);
        let mut rng = ChaCha8Rng::seed_from_u64(0);
        let t = template("{ $gen: { vector: { set: queries } } }");
        let drawn: Vec<Bson> = (0..3)
            .map(|_| generator.fill(&t, &mut rng).unwrap())
            .collect();
        assert_eq!(drawn[0], drawn[2]);
        assert_ne!(drawn[0], drawn[1]);
    }

    #[test]
    fn search_after_binds_the_term_to_its_walk() {
        let (pools, dataset) = (pools(), dataset());
        let walks = Walks {
            walks: vec![Walk {
                term: "middle".into(),
                tokens: BTreeMap::from([(10, "tok10".into())]),
            }],
        };
        let mut generator = Generator::new(&pools, &dataset, &walks);
        let filled = generator
            .fill(
                &template(
                    "{ q: { $gen: term }, searchAfter: { $gen: { searchAfter: { page: 10 } } } }",
                ),
                &mut ChaCha8Rng::seed_from_u64(1),
            )
            .unwrap();
        assert_eq!(
            filled,
            Bson::Document(bson::doc! { "q": "middle", "searchAfter": "tok10" })
        );
    }

    #[rstest::rstest]
    #[case(
        "{ $gen: { term: { hits: [10, 20] } } }",
        FillError::NoTermWithHits(10, 20)
    )]
    #[case("{ $gen: { phrase: { words: 9 } } }", FillError::NoPhrase(9))]
    #[case("{ $gen: { searchAfter: { page: 3 } } }", FillError::NoWalk(3))]
    #[case("{ $gen: { number: { field: rating, quantile: [0, 1] } } }", FillError::NoValues("rating".into()))]
    fn reports_what_the_pools_cannot_give(#[case] yaml: &str, #[case] error: FillError) {
        assert_eq!(fill_with_seed(yaml, 0), Err(error));
    }
}
