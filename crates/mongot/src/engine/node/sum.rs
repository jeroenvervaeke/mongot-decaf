//! A disjunction of many terms, such as the expansions of a fuzzy term, scored once: each match
//! gets the sum of its scores before the search asks about any window.
//!
//! The bounds of so many clauses add up far above any score, so a [`Boolean`](super::Boolean)
//! can tell few documents apart from the best hits and scores nearly every match anyway, asking
//! each clause about the candidates of each window. Summing term by term, window by window,
//! reads each posting once.

use rayon::prelude::*;

use super::boolean::{MANY, RARE_AMONG_MANY};
use super::{ANY, Hits, Node, float, norm};
use crate::engine::bm25::Scorer;
use crate::engine::field::Term;
use crate::engine::window::{EMPTY, FULL, Mask, WINDOW, combine, insert, slots};
use crate::engine::{Occur, load};

/// The matches of a disjunction with the sums of their scores, window by window.
pub struct Sums(Vec<Window>);

struct Window {
    docs: Mask,
    /// The sum of each document of `docs`, in their order.
    scores: Vec<f32>,
    best: f64,
}

impl Sums {
    /// The sums of `clauses` in a segment of `docs` documents, if they are many optional terms of
    /// which at least one has to match, and the boolean query would read most of their postings
    /// anyway.
    pub fn new(clauses: &[(Occur, Node<'_>)], minimum: u32, docs: usize) -> Option<Self> {
        if clauses.len() <= MANY || minimum > 1 {
            return None;
        }
        let terms: Vec<_> = clauses.iter().map(single_term).collect::<Option<_>>()?;
        if left_out(&terms) * 2 > terms.iter().map(|(term, _)| term.doc_freq()).sum() {
            return None;
        }
        // `sums` is room for the sums of one window, cleared again as they are read.
        let window = |sums: &mut Vec<f64>, window: usize| {
            let mut docs = EMPTY;
            // The scores of a document are added in double in the order of the clauses, as the
            // boolean query adds those of its optional clauses.
            for (term, scorer) in &terms {
                let norms = term.norms(window);
                term.each(window, &FULL, 0, |slot, posting| {
                    if let Some(sum) = sums.get_mut(slot) {
                        *sum += f64::from(scorer.score(float(term.freq(posting)), norm(&norms, slot)));
                    }
                    insert(&mut docs, slot);
                });
            }
            #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the double sum narrows to float, as in Lucene")]
            let scores: Vec<f32> = slots(&docs).map(|slot| sums.get_mut(slot).map_or(0.0, std::mem::take) as f32).collect();
            let best = scores.iter().map(|score| f64::from(*score)).fold(ANY, f64::max);
            Window { docs, scores, best }
        };
        let (windows, room) = (0..docs.div_ceil(WINDOW), || vec![0.0_f64; WINDOW]);
        // A query that runs alone has the threads to sum the windows of a segment at once.
        if load::threads() > 1 {
            return Some(Self(load::segments(|| windows.into_par_iter().map_init(room, window).collect())));
        }
        let mut sums = room();
        Some(Self(windows.map(|own| window(&mut sums, own)).collect()))
    }

    pub fn keep(&self, window: usize, docs: &mut Mask) {
        match self.0.get(window) {
            Some(own) => combine(docs, &own.docs, |a, b| a & b),
            None => *docs = EMPTY,
        }
    }

    /// Gives every match in a window its sum.
    pub fn score(&self, window: usize, hits: &mut Hits) {
        let own = self.0.get(window).into_iter();
        own.flat_map(|own| slots(&own.docs).zip(&own.scores)).for_each(|(slot, score)| hits.set(slot, *score));
    }

    /// The highest sum in a window.
    pub fn bound(&self, window: usize) -> f64 {
        self.0.get(window).map_or(ANY, |own| own.best)
    }

    pub fn matches(&self) -> usize {
        self.0.iter().map(|own| own.scores.len()).sum()
    }
}

/// The postings that the boolean query can leave out at best: those of the common terms that
/// weigh so little that together they do not reach the term that weighs most, so that a document
/// with only them may not be among the best hits. It reads the matches of the rare terms up front.
fn left_out(terms: &[(Term<'_>, &Scorer)]) -> usize {
    let mut by_weight: Vec<_> = terms.iter().map(|(term, scorer)| (scorer.weight, *term)).collect();
    by_weight.sort_by(|a, b| a.0.total_cmp(&b.0));
    let most = by_weight.last().map_or(0.0, |(weight, _)| *weight);
    let mut reach = 0.0;
    let light = by_weight.into_iter().take_while(|(weight, _)| {
        reach += weight;
        reach <= most
    });
    light.filter(|(_, term)| term.density() >= RARE_AMONG_MANY).map(|(_, term)| term.doc_freq()).sum()
}

/// The term and the scorer of an optional clause that is one term.
fn single_term<'n, 'a>((occur, node): &'n (Occur, Node<'a>)) -> Option<(Term<'a>, &'n Scorer)> {
    match node {
        Node::Terms(terms, scorer) if *occur == Occur::Should => match terms.as_slice() {
            [term] => Some((*term, scorer.as_ref())),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::engine::node::Boolean;
    use crate::engine::plan::plan;
    use crate::engine::{Engine, FieldName, Query};

    /// 2 windows of documents with `c` in each and two of the words `w0` to `w99`.
    fn engine() -> Engine {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let document = |id: usize| doc! {"_id": i64::try_from(id).unwrap(), "body": format!("c w{} w{} c", id % 100, id * 7 % 99)};
        let documents: Vec<_> = (0..2 * WINDOW).map(document).collect();
        engine.merge(vec![engine.analyze(&documents)]);
        engine
    }

    fn disjunction(words: &[(&str, f32)]) -> Query {
        let clause = |(word, boost): &(&str, f32)| (Occur::Should, Query::term(&FieldName::path("body"), word).boosted(*boost));
        Query::Boolean(words.iter().map(clause).collect())
    }

    fn bits(matches: Vec<(u32, f32)>) -> Vec<(u32, u32)> {
        matches.into_iter().map(|(doc, score)| (doc, score.to_bits())).collect()
    }

    #[test]
    fn many_terms_are_summed_to_the_scores_of_the_boolean_query() {
        let engine = engine();
        let words: Vec<(String, f32)> = (0..12_u16).map(|word| (format!("w{}", word * 3), 1.0 / (1.0 + 0.37 * f32::from(word)))).collect();
        let words: Vec<(&str, f32)> = words.iter().map(|(word, boost)| (word.as_str(), *boost)).collect();
        let query = disjunction(&words);
        let Some(Node::Summed(sums)) = plan(&engine, &query, 1.0).into_iter().next() else { panic!("summed") };
        let Query::Boolean(clauses) = &query else { unreachable!() };
        let nodes = clauses.iter().map(|(occur, query)| (*occur, plan(&engine, query, 1.0).into_iter().next().unwrap()));
        let boolean = Node::Boolean(Box::new(Boolean::new(nodes.collect(), 0)));
        let bounds: Vec<f64> = (0..2).map(|window| sums.bound(window)).collect();
        let summed = Node::Summed(sums).all(2 * WINDOW);
        for (window, bound) in bounds.into_iter().enumerate() {
            let own = summed.iter().filter(|(doc, _)| usize::try_from(*doc).unwrap() / WINDOW == window);
            assert_eq!(own.map(|(_, score)| f64::from(*score)).fold(ANY, f64::max), bound);
        }
        assert_eq!(bits(summed), bits(boolean.all(2 * WINDOW)));
    }

    #[test]
    fn a_disjunction_stays_boolean_when_most_postings_are_of_terms_too_light_to_matter() {
        let engine = engine();
        let words: Vec<String> = (0..12).map(|word| format!("w{word}")).collect();
        let words: Vec<(&str, f32)> = words.iter().map(|word| (word.as_str(), 1.0)).chain([("c", 0.01)]).collect();
        assert!(matches!(plan(&engine, &disjunction(&words), 1.0).as_slice(), [Node::Boolean(_)]));
    }
}
