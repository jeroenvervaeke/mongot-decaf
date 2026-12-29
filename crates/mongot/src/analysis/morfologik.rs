//! Lucene's `MorfologikFilter`: the lemmas of a word from a Morfologik dictionary, and the parts
//! of `UkrainianMorfologikAnalyzer` around it.
//! `resources/DumpDictionaries.java` converted the dictionaries of the reference build: `.fst` has the
//! words, each with the number of its line in `.lemmas`.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use super::dictionary::Words;
use super::filters::{Step, lowercase};
use crate::definition::{CharFilter, Mapping, Replacements};

/// A Morfologik dictionary.
pub(crate) struct Dictionary {
    words: Words,
    /// What a word becomes: its lemmas, between tabs, each as `start,end,appended`: how many
    /// characters to cut off the word at both ends and what to append.
    changes: Vec<&'static str>,
}

/// `morfologik-polish`, the dictionary of `MorfologikAnalyzer`.
pub(crate) static POLISH: LazyLock<Dictionary> = LazyLock::new(|| Dictionary {
    words: Words::new(include_bytes!("../../resources/morfologik/polish.fst")),
    changes: include_str!("../../resources/morfologik/polish.lemmas").lines().collect(),
});

/// `morfologik-ukrainian-search`, the dictionary of `UkrainianMorfologikAnalyzer`.
pub(crate) static UKRAINIAN: LazyLock<Dictionary> = LazyLock::new(|| Dictionary {
    words: Words::new(include_bytes!("../../resources/morfologik/ukrainian.fst")),
    changes: include_str!("../../resources/morfologik/ukrainian.lemmas").lines().collect(),
});

/// `MorfologikFilter`: a word becomes its lemmas, stacked on its position. The word is looked
/// up as it is and then in lower case. A keyword and a word the dictionary does not have stay.
pub(crate) fn filter(dictionary: &'static Dictionary) -> Step {
    Step::terms(move |token| {
        let found = || Some(dictionary.lemmas(&token.term)).filter(|lemmas| !lemmas.is_empty());
        let found = if token.keyword { None } else { found().or_else(|| Some(dictionary.lemmas(&lowercase(&token.term)))) };
        found.filter(|lemmas| !lemmas.is_empty()).unwrap_or_else(|| vec![token.term.clone()])
    })
}

/// The character filter of `UkrainianMorfologikAnalyzer`.
pub(crate) fn ukrainian_char_filter() -> CharFilter {
    let character = |code: &str| u32::from_str_radix(code, 16).ok().and_then(char::from_u32).map(String::from);
    let rows = super::rules::lines(include_str!("../../resources/morfologik/ukrainian_mapping.txt"));
    let pair = |row: &str| {
        let mut codes = row.split_whitespace();
        Some((character(codes.next()?)?, codes.next().and_then(character).unwrap_or_default()))
    };
    CharFilter::Mapping(Mapping { mappings: Replacements(rows.filter_map(pair).collect::<BTreeMap<_, _>>()) })
}

impl Dictionary {
    /// The lemmas of `word` in the order of the dictionary, one for each of its entries. Empty when
    /// the dictionary does not have the word.
    fn lemmas(&self, word: &str) -> Vec<String> {
        let changes = self.words.get(word).and_then(|line| self.changes.get(line)).map(|line| line.split('\t'));
        let lemma = |change: &str| {
            let mut fields = change.splitn(3, ',');
            let (start, end) = (fields.next()?.parse().ok()?, fields.next()?.parse::<usize>().ok()?);
            let kept = word.chars().take(word.chars().count().saturating_sub(end)).skip(start);
            Some(kept.chain(fields.next()?.chars()).collect())
        };
        changes.into_iter().flatten().filter_map(lemma).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::Analyzer;

    #[rstest::rstest]
    #[case(&POLISH, "liga", &["liga", "ligać"])]
    #[case(&POLISH, "ligi", &["lig", "liga"])]
    #[case(&POLISH, "Krakowie", &["Krak", "Kraków"])]
    #[case(&POLISH, "http", &["HyperText Transfer Protocol"])]
    #[case(&POLISH, "mam", &["mama", "mamić", "mieć"])]
    #[case(&POLISH, "xyzzy", &[])]
    #[case(&POLISH, "a;b", &[])]
    #[case(&POLISH, "", &[])]
    #[case(&UKRAINIAN, "києві", &["кий", "Кий", "Київ"])]
    #[case(&UKRAINIAN, "мати", &["мати", "мата", "мат"])]
    #[case(&UKRAINIAN, "xyzzy", &[])]
    fn a_word_has_the_lemmas_of_its_dictionary_entries(#[case] dictionary: &Dictionary, #[case] word: &str, #[case] expected: &[&str]) {
        assert_eq!(dictionary.lemmas(word), expected);
    }

    #[rstest::rstest]
    #[case("lucene.morfologik", "Mam Ligi xyzzy", &[("mama", 1), ("mamić", 0), ("mieć", 0), ("lig", 1), ("liga", 0), ("xyzzy", 1)])]
    #[case("lucene.ukrainian", "У Києві п\u{2019}ять ґанків", &[("кий", 2), ("Кий", 0), ("Київ", 0), ("п'ять", 1), ("ганок", 1)])]
    fn an_analyzer_stacks_the_lemmas_of_a_word(#[case] analyzer: &str, #[case] text: &str, #[case] expected: &[(&str, u32)]) {
        let expected: Vec<_> = expected.iter().map(|(term, increment)| ((*term).to_owned(), *increment)).collect();
        let tokens = Analyzer::stock(analyzer).unwrap().analyze(text);
        assert_eq!(tokens.into_iter().map(|token| (token.term, token.position_increment)).collect::<Vec<_>>(), expected);
    }
}
