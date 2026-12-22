//! Lucene's `TermAutomatonQuery`: the documents that contain any reading of a graph, which is a
//! series of stretches with alternative term sequences. A document scores once, on how often that is.

use std::collections::BTreeMap;

use super::bm25::Scorer;
use super::field::Field;
use super::node::float;
use super::window::narrow;
use super::{Automaton, DocId, Matches};

/// The word of a graph that any term of a text is, or a hole.
pub const ANY: &str = "*";

/// Positions are counted in `steps`, so with 0 all words are at the same one. The words are numbered by their place in `terms`.
pub fn graph_matches(field: &Field, graph: &[Vec<Vec<String>>], terms: &[&str], steps: u32, scorer: &Scorer) -> Matches {
    let Ok(automaton) = automaton(graph, terms) else { return Matches::new() };
    let mut texts: BTreeMap<DocId, BTreeMap<u32, Vec<u32>>> = BTreeMap::new();
    for (number, term) in (0..).zip(terms).filter_map(|(number, name)| Some((number, field.find(name)?))) {
        term.positions(|doc, position| texts.entry(doc).or_default().entry(position * steps).or_default().push(number));
    }
    let any = graph.iter().flatten().flatten().any(|word| word == ANY).then(|| narrow(terms.len()));
    let counted = texts.into_iter().map(|(doc, text)| (doc, readings_in(&automaton, &text, any))).filter(|(_, freq)| *freq > 0);
    counted.map(|(doc, freq)| (doc, scorer.score(float(freq), field.norms.get(doc)))).collect()
}

/// The automaton over the numbers of the words.
fn automaton(graph: &[Vec<Vec<String>>], terms: &[&str]) -> Result<Automaton, String> {
    let word = |word: &String| {
        let number = terms.iter().position(|term| term == word).map(narrow);
        Automaton::one_of(&[number.map_or((0, narrow(terms.len())), |number| (number, number))])
    };
    let path = |path: &Vec<String>| Automaton::concatenation(&path.iter().map(word).collect::<Vec<_>>());
    let stretch = |paths: &Vec<Vec<String>>| Ok(Automaton::union(&paths.iter().map(path).collect::<Result<Vec<_>, String>>()?));
    Automaton::concatenation(&graph.iter().map(stretch).collect::<Result<Vec<_>, String>>()?)?.determinized()
}

/// How often the automaton accepts words of a text, which has the numbers of the words at each
/// position (`TermAutomatonScorer.countMatches`). `any` is the number that only a word for any term has.
fn readings_in(automaton: &Automaton, text: &BTreeMap<u32, Vec<u32>>, any: Option<u32>) -> u32 {
    // The states that readings are in, at the position where they go on.
    let mut open: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    let (mut freq, mut last) = (0, None);
    for (position, words) in text {
        for passed in last.replace(*position).filter(|_| any.is_some()).map_or(0..0, |last| last..*position) {
            let states = open.get(&passed).into_iter().flatten();
            let next: Vec<usize> = states.filter_map(|state| automaton.after(*state, any?)).collect();
            open.entry(passed + 1).or_default().extend(next);
        }
        let here = open.get(position).cloned().unwrap_or_default();
        for word in words {
            let next: Vec<usize> = here.iter().chain([&0]).filter_map(|state| automaton.after(*state, *word)).collect();
            freq += narrow(next.iter().filter(|state| automaton.accepts(**state)).count());
            open.entry(position + 1).or_default().extend(next);
        }
    }
    freq
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::alternatives("a b|c", "a b a c a x", 2)]
    #[case::readings_of_two_lengths("a|bc d", "b c d a d", 2)]
    #[case::any_word_between("a * b", "a x b", 1)]
    #[case::no_word_between("a * b", "a b", 0)]
    // `a b b` is read with the word `b` in the middle, and with any word there.
    #[case::a_word_of_the_query_between("a * b", "a b b", 2)]
    fn readings_are_counted_as_lucene_counts_them(#[case] graph: &str, #[case] text: &str, #[case] freq: u32) {
        let path = |path: &str| path.chars().map(String::from).collect::<Vec<_>>();
        let graph: Vec<Vec<Vec<String>>> = graph.split(' ').map(|paths| paths.split('|').map(path).collect()).collect();
        let terms = ["a", "b", "c", "d"];
        let known = |word: &str| (0..).zip(terms).find(|(_, term)| *term == word).map(|(number, _)| number);
        let text = (0..).zip(text.split(' ')).filter_map(|(position, word)| Some((position, vec![known(word)?]))).collect();
        assert_eq!(readings_in(&automaton(&graph, &terms).unwrap(), &text, Some(4)), freq);
    }
}
