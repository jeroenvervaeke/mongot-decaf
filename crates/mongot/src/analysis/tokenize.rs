//! Tokenizers: the step of an analyzer that cuts a text into tokens.

use fancy_regex::Regex;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use super::Token;
use super::scanner::{self, Grammar};
use crate::definition::{MaxTokenLength, Tokenizer};

/// Lucene's `DEFAULT_MAX_TOKEN_LENGTH`, in UTF-16 units.
const LONGEST: usize = 255;

/// The tokenizer of the stock analyzers that a definition can name.
pub(crate) fn stock(name: &str) -> Tokenizer {
    let length = || MaxTokenLength { max_token_length: None };
    match name {
        "whitespace" => Tokenizer::Whitespace(length()),
        "keyword" => Tokenizer::Keyword,
        _ => Tokenizer::Standard(length()),
    }
}

/// `LetterTokenizer`.
pub(crate) fn letters(text: &str) -> Vec<Token> {
    let letters = runs(text, |c| c.general_category_group() == GeneralCategoryGroup::Letter);
    letters.flat_map(|(at, run)| pieces(at, run, LONGEST)).map(|span| token(text, span)).collect()
}

/// The token that a byte range of `text` makes.
pub(crate) fn token(text: &str, (start, end): (usize, usize)) -> Token {
    Token {
        term: text.get(start..end).unwrap_or_default().to_owned(),
        position_increment: 1,
        position_length: 1,
        start,
        end,
        keyword: false,
    }
}

/// The compiled pattern of a pattern tokenizer. The definition was validated, so it compiles.
pub(crate) fn pattern(tokenizer: &Tokenizer) -> Option<Regex> {
    match tokenizer {
        Tokenizer::RegexCaptureGroup(regex) => Regex::new(&regex.pattern).ok(),
        Tokenizer::RegexSplit(regex) => Regex::new(&regex.pattern).ok(),
        _ => None,
    }
}

/// The tokens of `text`. `pattern` is what [`pattern`] gave for the tokenizer.
pub(crate) fn tokenize(tokenizer: &Tokenizer, pattern: Option<&Regex>, text: &str) -> Vec<Token> {
    let max = |length: &MaxTokenLength| length.max_token_length.as_ref().map_or(LONGEST, |max| size(max.0));
    let spans: Vec<(usize, usize)> = match tokenizer {
        Tokenizer::Standard(length) => scanner::tokens(Grammar::Standard, text, max(length)),
        Tokenizer::UaxUrlEmail(length) => scanner::tokens(Grammar::UrlEmail, text, max(length)),
        Tokenizer::Whitespace(length) => runs(text, |c| !java_whitespace(c)).flat_map(|(at, run)| pieces(at, run, max(length))).collect(),
        Tokenizer::Keyword => vec![(0, text.len())],
        Tokenizer::EdgeGram(sizes) => {
            grams(text, size(sizes.min_gram.0), size(sizes.max_gram.0)).into_iter().take_while(|(start, _)| *start == 0).collect()
        }
        Tokenizer::NGram(sizes) => grams(text, size(sizes.min_gram.0), size(sizes.max_gram.0)),
        Tokenizer::RegexCaptureGroup(regex) => {
            let groups =
                pattern.iter().flat_map(|pattern| pattern.captures_iter(text)).filter_map(|found| found.ok()?.get(size(regex.group.0)));
            groups.map(|group| (group.start(), group.end())).filter(|(start, end)| end > start).collect()
        }
        Tokenizer::RegexSplit(_) => {
            let found = pattern.iter().flat_map(|pattern| pattern.find_iter(text)).flatten();
            let matches: Vec<(usize, usize)> = found.map(|found| (found.start(), found.end())).collect();
            let starts = std::iter::once(0).chain(matches.iter().map(|(_, end)| *end));
            let ends = matches.iter().map(|(start, _)| *start).chain(std::iter::once(text.len()));
            starts.zip(ends).filter(|(start, end)| end > start).collect()
        }
    };
    spans.into_iter().filter(|(start, end)| end > start || matches!(tokenizer, Tokenizer::Keyword)).map(|span| token(text, span)).collect()
}

pub(crate) fn size(number: i32) -> usize {
    usize::try_from(number).unwrap_or(0)
}

/// Java's `Character.isWhitespace`: Unicode white space without the no-break spaces, plus the
/// ASCII separator controls.
pub(crate) fn java_whitespace(c: char) -> bool {
    matches!(c, '\u{1c}'..='\u{1f}') || c.is_whitespace() && !matches!(c, '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}')
}

/// The maximal runs of characters that `inside` accepts, with where each starts.
fn runs(text: &str, inside: impl Fn(char) -> bool + Copy) -> impl Iterator<Item = (usize, &str)> {
    let offset = |run: &str| run.as_ptr().addr() - text.as_ptr().addr();
    text.split(move |c| !inside(c)).filter(|run| !run.is_empty()).map(move |run| (offset(run), run))
}

/// `text`, which starts at byte `at`, cut into pieces of `max` UTF-16 units, as Java counts
/// them. A character of two units is not cut in half: the piece ends after it.
fn pieces(at: usize, text: &str, max: usize) -> Vec<(usize, usize)> {
    let (mut cuts, mut units) = (vec![0], 0);
    for (index, c) in text.char_indices() {
        if units >= max {
            cuts.push(index);
            units = 0;
        }
        units += c.len_utf16();
    }
    cuts.push(text.len());
    cuts.windows(2).filter_map(|cut| Some((at + cut.first()?, at + cut.last()?))).collect()
}

/// The parts of `text` that Lucene's `SegmentingTokenizerBase` cuts at a time, with where each starts:
/// 1024 UTF-16 units, up to the last line end among them if there is one, and what is left at the end.
fn buffers(text: &str) -> impl Iterator<Item = (usize, &str)> {
    const SIZE: usize = 1024;
    let next = |at: usize| {
        let rest = text.get(at..).filter(|rest| !rest.is_empty())?;
        let (mut units, mut end, mut after_line) = (0, 0, None);
        for c in rest.chars() {
            units += c.len_utf16();
            if units > SIZE {
                break;
            }
            end += c.len_utf8();
            after_line = if matches!(c, '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}') { Some(end) } else { after_line };
        }
        Some((at, rest.get(..if units < SIZE { end } else { after_line.unwrap_or(end) })?))
    };
    std::iter::successors(next(0), move |(at, buffer)| next(at + buffer.len()))
}

/// What `SegmentingTokenizerBase` gives a tokenizer at a time: the sentences of each buffer, with where
/// they start.
pub(crate) fn sentences(text: &str) -> Vec<(usize, &str)> {
    let mut sentences = Vec::new();
    for (at, buffer) in buffers(text) {
        let breaks = super::sentences::breaks(buffer);
        let pairs = breaks.iter().zip(breaks.iter().skip(1));
        sentences.extend(pairs.filter_map(|(from, to)| Some((at + from, buffer.get(*from..*to)?))));
    }
    sentences
}

/// The pieces of `text` that are `min` to `max` characters long, by start and then by length.
pub(crate) fn grams(text: &str, min: usize, max: usize) -> Vec<(usize, usize)> {
    let mut bounds: Vec<usize> = text.char_indices().map(|(index, _)| index).collect();
    bounds.push(text.len());
    let mut grams = Vec::new();
    for (start, from) in bounds.iter().enumerate() {
        let ends = (min.max(1)..=max).filter_map(|length| bounds.get(start + length));
        grams.extend(ends.map(|to| (*from, *to)));
    }
    grams
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_run_of_letters_is_cut_at_the_longest_token() {
        let lengths: Vec<usize> = letters(&("a".repeat(300) + "1\u{e9}b")).iter().map(|token| token.term.len()).collect();
        assert_eq!(lengths, [255, 45, 3]);
    }

    /// A full buffer ends after its last line end, or where it is full.
    #[rstest::rstest]
    #[case("a".repeat(1030), &[(0, 1024), (1024, 6)])]
    #[case("a".repeat(1000) + "\n" + &"b".repeat(30), &[(0, 1001), (1001, 30)])]
    #[case("a\nb".to_owned(), &[(0, 3)])]
    #[case(String::new(), &[])]
    fn a_text_is_read_in_buffers(#[case] text: String, #[case] expected: &[(usize, usize)]) {
        assert_eq!(buffers(&text).map(|(at, buffer)| (at, buffer.len())).collect::<Vec<_>>(), expected);
    }
}
