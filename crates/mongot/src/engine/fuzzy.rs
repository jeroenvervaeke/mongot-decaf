//! Lucene's `FuzzyQuery`: the terms within an edit distance of a term, each boosted by how
//! close it is, scored with a shared document frequency.

use std::collections::BTreeMap;

use super::field::Field;
use super::window::{at, narrow};
use super::{DocFreq, Engine, FieldName, Occur, Query, max_clauses};

/// The query a `FuzzyQuery` rewrites to: the `max_expansions` closest terms of `field` that
/// share the first `prefix_length` characters of `term` and are at most `max_edits` edits away.
pub fn fuzzy_query(engine: &Engine, field: &FieldName, term: &str, max_edits: u32, prefix_length: u32, max_expansions: u32) -> Query {
    let length = term.chars().count();
    let fields = engine.postings(field);
    let close = all_close_terms(&fields, term, max_edits, prefix_length);
    let mut expansions: Vec<(f32, &str, usize)> = Vec::new();
    for (candidate, edits) in close {
        let boost = similarity(edits, length.min(candidate.chars().count()));
        expansions.push((boost, candidate, engine.doc_freq(&fields, candidate)));
    }
    // The closest terms win; among equally close ones, the first in term order.
    expansions.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
    // `TopTermsRewrite` never makes more clauses than a query may have.
    let mut kept: Vec<_> = expansions.into_iter().take(max_clauses()).zip(0..max_expansions).map(|kept| kept.0).collect();
    kept.sort_by(|a, b| a.1.cmp(b.1));
    let doc_freq = kept.iter().map(|(_, _, doc_freq)| *doc_freq).max();
    let term = |candidate: &str| Query::Terms(field.clone(), vec![candidate.to_owned()], DocFreq(doc_freq));
    let clauses = kept.iter().map(|(boost, candidate, _)| term(candidate).boosted(boost.max(0.0)));
    Query::compose(clauses.collect(), Occur::Should)
}

/// All terms within `max_edits` edits, at a constant score.
pub fn automaton_query(engine: &Engine, field: &FieldName, term: &str, max_edits: u32, prefix_length: u32) -> Query {
    let close = all_close_terms(&engine.postings(field), term, max_edits, prefix_length);
    Query::Terms(field.clone(), close.into_keys().map(str::to_owned).collect(), DocFreq(None)).constant()
}

fn all_close_terms<'a>(fields: &[Option<&'a Field>], term: &str, max_edits: u32, prefix_length: u32) -> BTreeMap<&'a str, u32> {
    let mut close = BTreeMap::new();
    fields.iter().flatten().for_each(|field| close_terms(field, term, max_edits, at(prefix_length), &mut close));
    close
}

/// Finds the terms of `field` that share the first `prefix_length` characters of `term` and are
/// at most `max_edits` edits away, each with its number of edits: the optimal string alignment
/// distance, in which swapping two neighbours is one edit. Neighbouring terms share the work for
/// the start they have in common, and the terms after a start that is too far away are skipped.
fn close_terms<'a>(field: &'a Field, term: &str, max_edits: u32, prefix_length: usize, close: &mut BTreeMap<&'a str, u32>) {
    let prefix: String = term.chars().take(prefix_length).collect();
    let mut walk = Walk::new(term.chars().skip(prefix_length).collect());
    let mut next = field.seek(&prefix);
    while let Some(name) = field.name(next).filter(|name| name.starts_with(&prefix) && !crate::stop::requested()) {
        let rest = name.get(prefix.len()..).unwrap_or_default();
        let shared = rest.chars().zip(&walk.steps).take_while(|(character, step)| *character == step.0).count();
        walk.truncate(shared);
        let reached = rest.char_indices().skip(shared).find_map(|(start, character)| {
            let least = walk.push(character);
            // A swap takes the edits from one step further back.
            (least.0 > max_edits && least.1 >= max_edits).then_some(prefix.len() + start + character.len_utf8())
        });
        if let Some(too_far) = reached {
            next = field.seek_past(next, name.get(..too_far).unwrap_or(name));
            continue;
        }
        if let Some(edits) = walk.edits.last().filter(|edits| **edits <= max_edits) {
            close.insert(name, *edits);
        }
        next += 1;
    }
}

/// The edits between the starts of a term and the starts of the wanted one.
struct Walk {
    wanted: Vec<char>,
    /// The characters of the term so far, each with the least of the edits after it.
    steps: Vec<(char, u32)>,
    /// For no character and after each one, the edits to every start of the wanted term.
    edits: Vec<u32>,
}

impl Walk {
    fn new(wanted: Vec<char>) -> Self {
        Self { edits: (0..=narrow(wanted.len())).collect(), wanted, steps: Vec::new() }
    }

    fn truncate(&mut self, characters: usize) {
        self.steps.truncate(characters);
        self.edits.truncate((characters + 1) * (self.wanted.len() + 1));
    }

    /// Adds a character. Gives the least of the edits after it and of those before it.
    fn push(&mut self, character: char) -> (u32, u32) {
        let width = self.wanted.len() + 1;
        let previous = self.steps.last().copied();
        let start = self.edits.len();
        let edits_at = |edits: &[u32], back: usize, index: usize| edits.get(start - back * width + index).copied().unwrap_or(u32::MAX - 1);
        let mut left = edits_at(&self.edits, 1, 0) + 1;
        let (mut least, mut before) = (left, '\0');
        self.edits.push(left);
        for (index, own) in self.wanted.iter().enumerate() {
            let replaced = edits_at(&self.edits, 1, index) + u32::from(*own != character);
            left = (left + 1).min(edits_at(&self.edits, 1, index + 1) + 1).min(replaced);
            if index > 0 && before == character && previous.is_some_and(|(swapped, _)| swapped == *own) {
                left = left.min(edits_at(&self.edits, 2, index - 1) + 1);
            }
            before = *own;
            least = least.min(left);
            self.edits.push(left);
        }
        self.steps.push((character, least));
        (least, previous.map_or(0, |(_, least)| least))
    }
}

/// `FuzzyTermsEnum`'s boost: 1 for the term itself, less per edit relative to the shorter of
/// the two terms.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "term lengths and edit counts are small")]
fn similarity(edits: u32, shorter_length: usize) -> f32 {
    if edits == 0 { 1.0 } else { 1.0 - edits as f32 / shorter_length as f32 }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn expansions(term: &str, max_edits: u32, prefix_length: u32, max_expansions: u32) -> Query {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        engine.upsert(&doc! {"_id": 1, "f": "heat head heart hat teah"});
        engine.upsert(&doc! {"_id": 2, "f": "head"});
        let field = FieldName::path("f");
        fuzzy_query(&engine, &field, term, max_edits, prefix_length, max_expansions)
    }

    #[test]
    fn the_closest_terms_are_kept_and_share_the_largest_document_frequency() {
        let term = |term: &str| Query::Terms(FieldName::path("f"), vec![term.into()], DocFreq(Some(2)));
        let kept = vec![term("head").boosted(0.75), term("heart").boosted(0.75), term("heat").boosted(1.0)];
        assert_eq!(expansions("heat", 1, 0, 3), Query::compose(kept, Occur::Should));
    }

    #[rstest::rstest]
    #[case("heat", 1, 0, 4)]
    #[case("heat", 2, 0, 5)]
    #[case("heat", 2, 2, 3)]
    #[case("heat", 2, 9, 1)]
    #[case("xyz", 2, 0, 0)]
    fn expansions_are_the_terms_within_the_edits_that_share_the_prefix(
        #[case] term: &str,
        #[case] max_edits: u32,
        #[case] prefix_length: u32,
        #[case] count: usize,
    ) {
        let clauses = match expansions(term, max_edits, prefix_length, 50) {
            Query::Boolean(clauses) => clauses.len(),
            _ => 1,
        };
        assert_eq!(clauses, count);
    }

    #[test]
    fn close_terms_are_those_a_comparison_with_every_term_finds() {
        // Every word of up to five letters of three, one of which takes two bytes.
        let mut words = vec![String::new()];
        for start in 0..121 {
            for letter in ['a', 'b', 'é'] {
                words.push(format!("{}{letter}", words[start]));
            }
        }
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        engine.upsert(&doc! {"_id": 1, "f": words.join(" ")});
        let fields = engine.postings(&FieldName::path("f"));
        for (term, prefix) in [("abéa", 0), ("ab", 0), ("ééab", 1), ("babab", 2), ("a", 1)] {
            for max_edits in 0..=2 {
                let (mut close, mut expected) = (BTreeMap::new(), BTreeMap::new());
                close_terms(fields[0].unwrap(), term, max_edits, prefix, &mut close);
                let start: String = term.chars().take(prefix).collect();
                for word in words.iter().skip(1).filter(|word| word.starts_with(&start)) {
                    let edits = u32::try_from(strsim::osa_distance(&term[start.len()..], &word[start.len()..])).unwrap();
                    if edits <= max_edits {
                        expected.insert(word.as_str(), edits);
                    }
                }
                assert_eq!(close, expected, "{term} {max_edits}");
            }
        }
    }
}
