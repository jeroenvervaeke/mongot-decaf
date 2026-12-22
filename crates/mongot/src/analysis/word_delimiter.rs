//! Lucene's `WordDelimiterGraphFilter`: a token is split into sub-words at characters that are
//! neither letters nor digits and, when asked, where the case changes or letters meet digits.
//! The sub-words, their concatenations and the original are written as Lucene orders them.

use std::collections::HashSet;

use unicode_properties::{GeneralCategory as Category, UnicodeGeneralCategory};

use super::Token;
use super::filters::{Step, Stream, lowercase};
use crate::definition::{DelimiterOptions, WordDelimiterGraph};

/// The filter of a definition. It counts offsets in UTF-16 units, as `Analyzer::analyze` gives
/// them to its steps.
pub(crate) fn step(definition: &WordDelimiterGraph) -> Step {
    let options = definition.delimiter_options.clone().unwrap_or_default();
    let ignore_case = definition.protected_words.as_ref().is_none_or(|protected| protected.ignore_case);
    let fold = move |word: &str| if ignore_case { lowercase(word) } else { word.to_owned() };
    let protected: HashSet<String> =
        definition.protected_words.iter().flat_map(|protected| &protected.words).map(|word| fold(&word.0)).collect();
    Step::Stream(Box::new(move |stream| {
        let mut out: Vec<Token> = Vec::new();
        // Increments of tokens that left nothing.
        let mut pending = 0;
        for token in stream.tokens {
            if options.ignore_keywords && token.keyword {
                out.push(token);
                continue;
            }
            pending += token.position_increment;
            let text: Vec<u16> = token.term.encode_utf16().collect();
            let mut words = Words::new(&text, &options);
            words.advance();
            if words.word() == Some((0, text.len())) || protected.contains(&fold(&token.term)) {
                out.push(Token { position_increment: std::mem::take(&mut pending), ..token });
                continue;
            }
            if words.word().is_none() {
                // Only delimiters: the token goes, or stays as it is when originals are kept.
                if options.preserve_original {
                    pending = 0;
                    out.push(token);
                }
                continue;
            }
            let mut position = 0;
            for part in parts(&text, words, &options) {
                out.push(Token {
                    term: String::from_utf16_lossy(part.text.as_deref().or(text.get(part.from..part.to)).unwrap_or_default()),
                    position_increment: std::mem::take(&mut pending) + part.position - position,
                    position_length: part.end.saturating_sub(part.position).max(1),
                    // The reference does not ask the filter to adjust offsets.
                    ..token
                });
                position = part.position;
            }
        }
        Stream { tokens: out, ..stream }
    }))
}

/// What the filter writes for a token: a sub-word, a concatenation (with its own text) or the
/// original, at a position among the sub-words and over a range of the token's units.
struct Part {
    text: Option<Vec<u16>>,
    position: u32,
    /// The position after the last sub-word it stands for.
    end: u32,
    from: usize,
    to: usize,
}

/// A run of sub-words of one kind that is written as one word (`WordDelimiterConcatenation`).
#[derive(Default)]
struct Concatenation {
    text: Vec<u16>,
    kind: u8,
    position: u32,
    from: usize,
    to: usize,
    words: usize,
}

/// `bufferWordParts`: the parts of a token that has sub-words, in the order they are written.
fn parts(text: &[u16], mut words: Words, options: &DelimiterOptions) -> Vec<Part> {
    let concatenates = |kind: u8| options.concatenate_words && kind & ALPHA != 0 || options.concatenate_numbers && kind & DIGIT != 0;
    let generates = |kind: u8| options.generate_word_parts && kind & ALPHA != 0 || options.generate_number_parts && kind & DIGIT != 0;
    let mut parts: Vec<Part> = Vec::new();
    let (mut position, mut last_run) = (0, 0);
    let (mut run, mut all) = (Concatenation::default(), Concatenation::default());
    if options.preserve_original {
        parts.push(Part { text: None, position: 0, end: 1, from: 0, to: text.len() });
    }
    // A concatenation ends where the sub-words written so far end.
    let write = |parts: &mut Vec<Part>, run: &Concatenation, end: u32| {
        parts.push(Part { text: Some(run.text.clone()), position: run.position, end, from: run.from, to: run.to })
    };
    let flush = |parts: &mut Vec<Part>, run: &mut Concatenation, position: &mut u32, last_run: &mut usize| {
        if *position == run.position {
            *position += 1;
        }
        *last_run = run.words;
        if run.words != 1 || !generates(run.kind) {
            write(parts, run, *position);
        }
        *run = Concatenation::default();
    };
    let single = words.is_single();
    while let Some((from, to)) = words.word() {
        let kind = words.kind();
        if single {
            parts.push(Part { text: None, position, end: position + 1, from, to });
            position += 1;
            break;
        }
        if !run.text.is_empty() && run.kind & kind == 0 {
            flush(&mut parts, &mut run, &mut position, &mut last_run);
        }
        let add = |to_run: &mut Concatenation| {
            if to_run.text.is_empty() {
                (to_run.kind, to_run.from, to_run.position) = (kind, from, position);
            }
            to_run.text.extend(text.get(from..to).unwrap_or_default());
            (to_run.to, to_run.words) = (to, to_run.words + 1);
        };
        if concatenates(kind) {
            add(&mut run);
        }
        if options.concatenate_all {
            add(&mut all);
        }
        if generates(kind) {
            parts.push(Part { text: None, position, end: position + 1, from, to });
            position += 1;
        }
        words.advance();
    }
    if !run.text.is_empty() {
        flush(&mut parts, &mut run, &mut position, &mut last_run);
    }
    if !all.text.is_empty() && all.words > last_run {
        if position == all.position {
            position += 1;
        }
        write(&mut parts, &all, position);
    }
    // The original spans every position written.
    if let (true, Some(original)) = (options.preserve_original, parts.first_mut()) {
        original.end = position.max(1);
    }
    // The original stays first; the rest goes by where it starts, the longer part first.
    let sorted = parts.get_mut(usize::from(options.preserve_original)..).unwrap_or_default();
    sorted.sort_by_key(|part| (part.from, std::cmp::Reverse(part.to)));
    parts
}

const LOWER: u8 = 1;
const UPPER: u8 = 2;
const DIGIT: u8 = 4;
const DELIMITER: u8 = 8;
const ALPHA: u8 = LOWER | UPPER;

/// `WordDelimiterIterator`: the sub-words of a token, one after another.
struct Words<'a> {
    text: &'a [u16],
    options: &'a DelimiterOptions,
    /// The token without the delimiters around it.
    bounds: (usize, usize),
    final_possessive: bool,
    skip_possessive: bool,
    current: usize,
    /// The end of the current sub-word; `None` when there are no more.
    end: Option<usize>,
}

impl<'a> Words<'a> {
    fn new(text: &'a [u16], options: &'a DelimiterOptions) -> Self {
        let delimiter = |unit: &u16| kind(*unit) & DELIMITER != 0;
        let start = text.iter().position(|unit| !delimiter(unit)).unwrap_or(text.len());
        let end = text.iter().rposition(|unit| !delimiter(unit)).map_or(start, |last| last + 1);
        let mut words =
            Self { text, options, bounds: (start, end), final_possessive: false, skip_possessive: false, current: 0, end: Some(0) };
        words.final_possessive = words.ends_with_possessive(end);
        words
    }

    /// The current sub-word.
    fn word(&self) -> Option<(usize, usize)> {
        Some((self.current, self.end?))
    }

    fn advance(&mut self) {
        let Some(end) = self.end else { return };
        self.current = end + if std::mem::take(&mut self.skip_possessive) { 2 } else { 0 };
        let at = |index: usize| self.text.get(index).map_or(DELIMITER, |unit| kind(*unit));
        while self.current < self.bounds.1 && at(self.current) & DELIMITER != 0 {
            self.current += 1;
        }
        if self.current >= self.bounds.1 {
            self.end = None;
            return;
        }
        let mut last = at(self.current);
        let mut end = self.current + 1;
        while end < self.bounds.1 && !self.is_break(last, at(end)) {
            last = at(end);
            end += 1;
        }
        self.skip_possessive = end + 1 < self.bounds.1 && self.ends_with_possessive(end + 2);
        self.end = Some(end);
    }

    /// The kind of the current sub-word: letters, digits, or both for a surrogate.
    fn kind(&self) -> u8 {
        match self.text.get(self.current).map_or(0, |unit| kind(*unit)) {
            LOWER | UPPER => ALPHA,
            other => other,
        }
    }

    fn is_single(&self) -> bool {
        let end = self.bounds.1 - if self.final_possessive { 2 } else { 0 };
        self.word() == Some((self.bounds.0, end))
    }

    fn is_break(&self, last: u8, next: u8) -> bool {
        let (alpha, digit) = (|kind: u8| kind & ALPHA != 0, |kind: u8| kind & DIGIT != 0);
        let same = next & last != 0;
        let case = !self.options.split_on_case_change && alpha(last) && alpha(next);
        let capitalized = last & UPPER != 0 && alpha(next);
        let numeric = !self.options.split_on_numerics && (alpha(last) && digit(next) || digit(last) && alpha(next));
        !(same || case || capitalized || numeric)
    }

    /// Whether `'s` ends at `position`, behind a letter and in front of a delimiter or the end.
    fn ends_with_possessive(&self, position: usize) -> bool {
        let at = |back: usize| position.checked_sub(back).and_then(|index| self.text.get(index)).copied();
        let apostrophe_s = at(2) == Some(u16::from(b'\'')) && [Some(u16::from(b's')), Some(u16::from(b'S'))].contains(&at(1));
        let after = position == self.bounds.1 || self.text.get(position).is_some_and(|unit| kind(*unit) & DELIMITER != 0);
        self.options.stem_english_possessive && apostrophe_s && at(3).is_some_and(|unit| kind(unit) & ALPHA != 0) && after
    }
}

/// `WordDelimiterIterator.charType`: Lucene's table for the first 256 characters, and the
/// general category for the others. Half a surrogate pair is a letter and a digit, so that it
/// never splits.
fn kind(unit: u16) -> u8 {
    let Some(c) = char::from_u32(u32::from(unit)) else { return ALPHA | DIGIT };
    if unit < 256 {
        return match c {
            _ if c.is_lowercase() => LOWER,
            _ if c.is_uppercase() => UPPER,
            _ if c.is_ascii_digit() => DIGIT,
            _ => DELIMITER,
        };
    }
    match c.general_category() {
        Category::UppercaseLetter => UPPER,
        Category::LowercaseLetter => LOWER,
        Category::TitlecaseLetter | Category::ModifierLetter | Category::OtherLetter => ALPHA,
        Category::NonspacingMark | Category::EnclosingMark | Category::SpacingMark => ALPHA,
        Category::DecimalNumber | Category::LetterNumber | Category::OtherNumber => DIGIT,
        _ => DELIMITER,
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::bsonx::{Context, from_document};

    fn written(options: bson::Document, text: &str) -> Vec<String> {
        let definition: WordDelimiterGraph = from_document(&Context::root(), &doc! {"delimiterOptions": options}).unwrap();
        let (start, end) = (0, text.encode_utf16().count());
        let token = Token { term: text.to_owned(), position_increment: 1, position_length: 1, start, end, keyword: false };
        step(&definition)
            .apply(vec![token].into())
            .tokens
            .into_iter()
            .map(|t| format!("{}|{}|{}|{}|{}", t.term, t.position_increment, t.position_length, t.start, t.end))
            .collect()
    }

    /// Outputs of Lucene's filter: term, increment, length and offsets.
    #[rstest::rstest]
    #[case(doc! {}, "PowerShot-SD500's", &["Power|1|1|0|17", "Shot|1|1|0|17", "SD|1|1|0|17", "500|1|1|0|17", "s|1|1|0|17"])]
    #[case(doc! {}, "O'Neil's", &["O|1|1|0|8", "Neil|1|1|0|8"])]
    #[case(doc! {"concatenateAll": true, "preserveOriginal": true}, "Wi-Fi", &["Wi-Fi|1|2|0|5", "WiFi|0|2|0|5", "Wi|0|1|0|5", "Fi|1|1|0|5"])]
    #[case(doc! {"concatenateWords": true}, "wi-fi", &["wifi|1|2|0|5", "wi|0|1|0|5", "fi|1|1|0|5"])]
    #[case(doc! {"generateWordParts": false, "concatenateWords": true}, "a-b-c9", &["abc|1|1|0|6", "9|1|1|0|6"])]
    #[case(doc! {}, "--", &[])]
    fn a_token_is_written_as_its_parts(#[case] options: bson::Document, #[case] text: &str, #[case] expected: &[&str]) {
        assert_eq!(written(options, text), expected);
    }
}
