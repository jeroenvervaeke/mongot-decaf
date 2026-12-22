//! The analyzer of an `autocomplete` field (`AutocompleteAnalyzerProvider`): the words of a
//! text and its shingles of two and three words, each cut into grams.

use serde::Deserialize;

use super::normalize::{Form, normalize};
use super::{Analyzer, Token};

/// Which parts of a word or shingle are indexed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(clippy::enum_variant_names, reason = "the variants are named as the values of `tokenization`")]
enum Tokenization {
    /// Its beginnings.
    #[default]
    EdgeGram,
    /// Its endings, indexed reversed.
    RightEdgeGram,
    /// Every part of it.
    NGram,
}

/// The mapping of an `autocomplete` field.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Autocomplete {
    min_grams: usize,
    /// The length of the longest indexed gram.
    pub max_grams: usize,
    fold_diacritics: bool,
    tokenization: Tokenization,
    /// The name of the analyzer that splits a text into words, `lucene.standard` if not given.
    #[serde(rename = "analyzer")]
    pub analyzer_name: Option<String>,
    /// The analyzer itself, once the names in the definition are resolved.
    #[serde(skip)]
    pub analyzer: Analyzer,
}

impl Default for Autocomplete {
    fn default() -> Self {
        Self {
            min_grams: 2,
            max_grams: 15,
            fold_diacritics: true,
            tokenization: Tokenization::default(),
            analyzer_name: None,
            analyzer: Analyzer::default(),
        }
    }
}

impl Autocomplete {
    /// The grams to index for `text`, and how many positions of removed words follow them
    /// ([`Analyzer::analyze_value`]). The first gram of a word has a position of its own.
    pub fn analyze_value(&self, text: &str) -> (Vec<Token>, u32) {
        let (mut words, end_gap) = self.analyzer.analyze_value(text);
        words.iter_mut().for_each(|word| word.term = self.fold(&word.term));
        let mut tokens = Vec::new();
        for mut shingle in shingles(&words, end_gap, text.len()) {
            for term in self.grams(&self.ordered(std::mem::take(&mut shingle.term))) {
                tokens.push(Token { term, position_increment: std::mem::take(&mut shingle.position_increment), ..shingle.clone() });
            }
        }
        (tokens, end_gap)
    }

    /// The words of a query string, as the analyzer of the field splits them.
    pub fn words(&self, text: &str) -> Vec<String> {
        self.analyzer.analyze(text).into_iter().map(|word| word.term).collect()
    }

    /// The gram to search for a query string or one of its words: what indexing does to a word,
    /// cut to the longest indexed gram. `None` when the analyzer drops it, like a stop word.
    pub fn normalize(&self, text: &str) -> Result<Option<String>, String> {
        let normalized = self.analyzer.normalized(text)?;
        Ok(normalized.map(|term| self.truncated(self.ordered(self.fold(&term)))))
    }

    /// `ICUFoldingFilter`, unless the field keeps diacritics.
    fn fold(&self, term: &str) -> String {
        if self.fold_diacritics { normalize(Form::Utr30, term) } else { term.to_owned() }
    }

    /// Endings are indexed as the beginnings of the reversed text.
    fn ordered(&self, term: String) -> String {
        if self.tokenization == Tokenization::RightEdgeGram { term.chars().rev().collect() } else { term }
    }

    /// `EdgeNGramTokenFilter` and `NGramTokenFilter` with `preserveOriginal`, then
    /// `TruncateTokenFilter`: a term too short for a gram is kept, and a term longer than the
    /// longest gram is added once more, cut to that length.
    fn grams(&self, term: &str) -> Vec<String> {
        let characters: Vec<char> = term.chars().collect();
        if characters.len() < self.min_grams {
            return vec![self.truncated(term.to_owned())];
        }
        let starts = if self.tokenization == Tokenization::NGram { characters.len() } else { 1 };
        let ranges = (0..starts).flat_map(|start| (self.min_grams..=self.max_grams).map(move |size| start..start + size));
        let whole = (characters.len() > self.max_grams).then_some(0..characters.len());
        let grams = ranges.chain(whole).filter_map(|range| characters.get(range));
        grams.map(|gram| self.truncated(gram.iter().collect())).collect()
    }

    /// `TruncateTokenFilter`: it counts UTF-16 units, and half of a character is U+FFFD to Lucene.
    fn truncated(&self, term: String) -> String {
        if term.len() <= self.max_grams {
            return term;
        }
        let units: Vec<u16> = term.encode_utf16().take(self.max_grams).collect();
        String::from_utf16_lossy(&units)
    }
}

/// `ShingleFilter` for one to three words: each word, then the shingles that start with it,
/// with the position increment of each. A position that a removed word left empty is the
/// filler `_` in a shingle, and stands right before the next word or at the end of the text.
fn shingles(words: &[Token], end_gap: u32, end: usize) -> Vec<Token> {
    let fillers = |gap: u32, at: usize| (0..gap.min(2)).map(move |_| (None, at, at));
    let mut slots: Vec<(Option<&str>, usize, usize)> = Vec::new();
    for word in words {
        slots.extend(fillers(word.position_increment.saturating_sub(1), word.start));
        slots.push((Some(&word.term), word.start, word.end));
    }
    slots.extend(fillers(end_gap, end));
    let mut shingles = Vec::new();
    for start in 0..slots.len() {
        let mut position_increment = 1;
        for shingle in (1..=3).filter_map(|size| slots.get(start..start + size)) {
            if let (true, Some(first), Some(last)) = (shingle.iter().any(|slot| slot.0.is_some()), shingle.first(), shingle.last()) {
                let filled: Vec<&str> = shingle.iter().map(|slot| slot.0.unwrap_or("_")).collect();
                let position_increment = std::mem::take(&mut position_increment);
                shingles.push(Token { term: filled.join(" "), position_increment, start: first.1, end: last.2, ..Token::default() });
            }
        }
    }
    shingles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(tokenization: Tokenization, min_grams: usize, max_grams: usize) -> Autocomplete {
        Autocomplete { min_grams, max_grams, tokenization, ..Autocomplete::default() }
    }

    fn terms(field: &Autocomplete, text: &str) -> Vec<String> {
        field.analyze_value(text).0.into_iter().map(|token| token.term).collect()
    }

    #[rstest::rstest]
    #[case(Tokenization::EdgeGram, "Café", &["ca", "caf", "caf"])]
    #[case(Tokenization::RightEdgeGram, "Café", &["ef", "efa", "efa"])]
    #[case(Tokenization::NGram, "Café", &["ca", "caf", "af", "afe", "fe", "caf"])]
    // A word too short for a gram is kept; one longer than the longest gram is added once more, cut.
    #[case(Tokenization::EdgeGram, "a", &["a"])]
    #[case(Tokenization::EdgeGram, "uno", &["un", "uno"])]
    fn a_word_is_cut_into_grams(#[case] tokenization: Tokenization, #[case] text: &str, #[case] expected: &[&str]) {
        assert_eq!(terms(&field(tokenization, 2, 3), text), expected);
    }

    #[test]
    fn shingles_of_two_and_three_words_follow_each_word() {
        let tokens = field(Tokenization::EdgeGram, 4, 4).analyze_value("a b c d").0;
        let found: Vec<(&str, u32)> = tokens.iter().map(|token| (token.term.as_str(), token.position_increment)).collect();
        let expected = [
            ("a", 1),
            ("a b", 0),
            ("a b ", 0),
            ("a b ", 0),
            ("b", 1),
            ("b c", 0),
            ("b c ", 0),
            ("b c ", 0),
            ("c", 1),
            ("c d", 0),
            ("d", 1),
        ];
        assert_eq!(found, expected);
    }

    #[test]
    fn a_removed_word_is_a_filler_in_shingles() {
        let word = |term: &str, position_increment| Token { term: term.into(), position_increment, ..Token::default() };
        let found: Vec<String> = shingles(&[word("salt", 1), word("pepper", 2)], 1, 0).into_iter().map(|shingle| shingle.term).collect();
        assert_eq!(found, ["salt", "salt _", "salt _ pepper", "_ pepper", "_ pepper _", "pepper", "pepper _"]);
    }

    #[test]
    fn an_empty_text_is_one_word_of_the_keyword_analyzer() {
        let keyword = Autocomplete { analyzer: Analyzer::stock("lucene.keyword").unwrap(), ..Autocomplete::default() };
        assert_eq!(terms(&keyword, ""), [""]);
    }

    #[rstest::rstest]
    #[case(Tokenization::EdgeGram, "CAFÉ Olé", "cafe")]
    #[case(Tokenization::RightEdgeGram, "Uno", "onu")]
    fn a_query_is_normalized_like_an_indexed_word(#[case] tokenization: Tokenization, #[case] text: &str, #[case] expected: &str) {
        assert_eq!(field(tokenization, 2, 4).normalize(text).unwrap().unwrap(), expected);
    }
}
