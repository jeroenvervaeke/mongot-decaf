//! Character filters and the steps after the tokenizer, built from the typed definition of a
//! custom analyzer or by a stock analyzer.

use std::collections::{BTreeMap, HashSet};

use fancy_regex::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use super::html_strip;
use super::normalize::{self, Form, normalize};
use super::tokenize::{self, java_whitespace, size};
use super::{Token, Units};
use super::{kstem, phonetic, rules, stem, stempel};
use crate::definition::{self, CharFilter, NormalizationForm, OriginalTokens, TermNotInBounds, TokenFilter};

type Rewrite = Box<dyn Fn(&str) -> String + Send + Sync>;
type Expand = Box<dyn Fn(&Token) -> Vec<Token> + Send + Sync>;

/// One step of an analyzer after the tokenizer.
pub(crate) enum Step {
    /// Rewrites every term. `Analyzer::normalize` applies these steps too.
    Each(Rewrite),
    /// Replaces a token by tokens stacked on its position. Without any, the token is dropped and
    /// the next one is further away.
    Terms(Expand),
    /// Rewrites the whole stream.
    Stream(Box<dyn Fn(Stream) -> Stream + Send + Sync>),
}

/// What a step works on: the tokens of a text, with offsets in UTF-16 units.
#[derive(Default)]
pub(crate) struct Stream {
    pub tokens: Vec<Token>,
    /// The positions of removed tokens after the last one.
    pub end_gap: u32,
    /// Where the text ends.
    pub end: usize,
}

impl From<Vec<Token>> for Stream {
    fn from(tokens: Vec<Token>) -> Self {
        Self { tokens, ..Self::default() }
    }
}

impl Step {
    pub(crate) fn apply(&self, mut stream: Stream) -> Stream {
        match self {
            Self::Each(rewrite) => {
                stream.tokens.iter_mut().for_each(|token| token.term = rewrite(&token.term));
                stream
            }
            Self::Stream(rewrite) => rewrite(stream),
            Self::Terms(expand) => {
                let (mut out, mut gap) = (Vec::new(), 0);
                for token in stream.tokens {
                    let increments = std::iter::once(token.position_increment + gap).chain(std::iter::repeat(0));
                    let stacked = expand(&token).into_iter().zip(increments);
                    let before = out.len();
                    out.extend(stacked.map(|(stacked, position_increment)| Token { position_increment, ..stacked }));
                    gap = if out.len() == before { gap + token.position_increment } else { 0 };
                }
                Stream { tokens: out, end_gap: stream.end_gap + gap, ..stream }
            }
        }
    }

    pub(crate) fn each(rewrite: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self::Each(Box::new(rewrite))
    }

    /// Rewrites every term that is not a keyword.
    pub(crate) fn stem(stem: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self::terms(move |token| vec![if token.keyword { token.term.clone() } else { stem(&token.term) }])
    }

    /// Keeps the tokens whose term `keep` accepts.
    pub(crate) fn keep(keep: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        Self::terms(move |token| if keep(&token.term) { vec![token.term.clone()] } else { Vec::new() })
    }

    /// Drops the tokens whose term is one of `words`.
    pub(crate) fn stop(words: impl IntoIterator<Item = String>) -> Self {
        let words: HashSet<String> = words.into_iter().collect();
        Self::keep(move |term| !words.contains(term))
    }

    /// Replaces every token by the terms that `expand` gives for it.
    pub(crate) fn terms(expand: impl Fn(&Token) -> Vec<String> + Send + Sync + 'static) -> Self {
        Self::Terms(Box::new(move |token| expand(token).into_iter().map(|term| Token { term, ..token.clone() }).collect()))
    }
}

/// Java's `Character.isLetter`.
pub(crate) fn is_letter(c: char) -> bool {
    c.general_category_group() == GeneralCategoryGroup::Letter
}

/// Java's `Character.toLowerCase` for every character: no final sigma, and `İ` becomes `i`.
/// Java's `Character.toLowerCase` of every character.
pub fn lowercase(term: &str) -> String {
    term.chars().filter_map(|c| c.to_lowercase().next()).collect()
}

static ASCII: std::sync::LazyLock<BTreeMap<char, &'static str>> = std::sync::LazyLock::new(|| {
    let rows = include_str!("../../resources/ascii_folding.txt").lines().filter_map(|row| row.split_once('\t'));
    rows.flat_map(|(ascii, folded)| folded.chars().map(move |c| (c, ascii))).collect()
});

/// Lucene's `ASCIIFoldingFilter`.
fn ascii_fold(term: &str) -> String {
    term.chars().map(|c| ASCII.get(&c).map_or_else(|| c.to_string(), |ascii| (*ascii).to_owned())).collect()
}

impl From<&TokenFilter> for Step {
    fn from(filter: &TokenFilter) -> Self {
        let includes =
            |tokens: &Option<OriginalTokens>, default: bool| tokens.as_ref().map_or(default, |tokens| *tokens == OriginalTokens::Include);
        match filter {
            TokenFilter::Lowercase => Self::each(lowercase),
            TokenFilter::AsciiFolding(folding) => {
                let include = includes(&folding.original_tokens, false);
                if include {
                    // The original follows the folded term when folding changed it.
                    Self::terms(move |token| {
                        let folded = ascii_fold(&token.term);
                        let original = Some(token.term.clone()).filter(|original| *original != folded);
                        std::iter::once(folded).chain(original).collect()
                    })
                } else {
                    Self::each(ascii_fold)
                }
            }
            TokenFilter::IcuFolding => Self::each(|term| normalize(Form::Utr30, term)),
            TokenFilter::IcuNormalizer(normalizer) => {
                let form = normalizer.normalization_form.clone();
                Self::each(move |term| match form {
                    NormalizationForm::Nfc => term.nfc().collect(),
                    NormalizationForm::Nfd => term.nfd().collect(),
                    NormalizationForm::Nfkc => term.nfkc().collect(),
                    NormalizationForm::Nfkd => term.nfkd().collect(),
                })
            }
            TokenFilter::DaitchMokotoffSoundex(soundex) => phonetic::daitch_mokotoff(includes(&soundex.original_tokens, true)),
            TokenFilter::DoubleMetaphone(metaphone) => phonetic::double_metaphone(
                includes(&metaphone.original_tokens, true),
                metaphone.max_code_length.as_ref().map_or(4, |max| size(max.0)),
            ),
            TokenFilter::EdgeGram(grams) | TokenFilter::NGram(grams) => {
                let (min, max) = (size(grams.min_gram.0), size(grams.max_gram.0));
                let (edge, include) = (matches!(filter, TokenFilter::EdgeGram(_)), grams.term_not_in_bounds == TermNotInBounds::Include);
                Self::terms(move |token| {
                    let spans = tokenize::grams(&token.term, min, max).into_iter().filter(|(start, _)| !edge || *start == 0);
                    let mut terms: Vec<String> = spans.filter_map(|(start, end)| Some(token.term.get(start..end)?.to_owned())).collect();
                    let length = token.term.chars().count();
                    terms.extend((include && (length < min || length > max)).then(|| token.term.clone()));
                    terms
                })
            }
            TokenFilter::KeywordRepeat => Self::Terms(Box::new(|token| vec![Token { keyword: true, ..token.clone() }, token.clone()])),
            TokenFilter::Length(length) => {
                let (min, max) = (length.min.as_ref().map_or(0, |min| size(min.0)), length.max.as_ref().map_or(255, |max| size(max.0)));
                Self::keep(move |term| (min..=max).contains(&term.encode_utf16().count()))
            }
            TokenFilter::LimitTokenCount(limit) => {
                let count = size(limit.max_token_count.0);
                Self::Stream(Box::new(move |mut stream| {
                    // Lucene does not read on to the end.
                    stream.end_gap = if stream.tokens.len() < count { stream.end_gap } else { 0 };
                    stream.tokens.truncate(count);
                    stream
                }))
            }
            TokenFilter::Regex(replace) => {
                let pattern = Regex::new(&replace.pattern).ok();
                let replacement = pattern.as_ref().map_or_else(String::new, |p| template(&replace.replacement, p.captures_len()));
                let limit = if replace.matches == definition::Matches::All { 0 } else { 1 };
                Self::terms(move |token| {
                    let replaced = pattern.as_ref().map(|p| p.replacen(&token.term, limit, replacement.as_str()).into_owned());
                    vec![replaced.unwrap_or_else(|| token.term.clone())]
                })
            }
            TokenFilter::RemoveDuplicates => Self::Stream(Box::new(|mut stream| {
                let mut seen: HashSet<String> = HashSet::new();
                stream.tokens.retain(|token| {
                    if token.position_increment > 0 {
                        seen.clear();
                    }
                    seen.insert(token.term.clone())
                });
                stream
            })),
            TokenFilter::Reverse => Self::terms(|token| vec![token.term.chars().rev().collect()]),
            TokenFilter::Shingle(shingle) => {
                let sizes = size(shingle.min_shingle_size.0)..=size(shingle.max_shingle_size.0);
                Self::Stream(Box::new(move |stream| Stream { tokens: shingles(&stream, sizes.clone()), ..stream }))
            }
            TokenFilter::Stopword(stop) if stop.ignore_case => {
                let words: HashSet<String> = stop.tokens.0.iter().map(|word| lowercase(word)).collect();
                Self::keep(move |term| !words.contains(&lowercase(term)))
            }
            TokenFilter::Stopword(stop) => Self::stop(stop.tokens.0.iter().cloned()),
            TokenFilter::Trim => Self::terms(|token| vec![token.term.trim_matches(java_whitespace).to_owned()]),
            TokenFilter::WordDelimiterGraph(delimiter) => super::word_delimiter::step(delimiter),
            TokenFilter::EnglishPossessive => {
                let strip = rules::table("english_possessive");
                Self::terms(move |token| vec![strip(&token.term)])
            }
            TokenFilter::EnglishMinimalStemming => Self::stem(rules::table("english_minimal")),
            TokenFilter::PorterStemming => Self::stem(stem::porter),
            TokenFilter::SnowballStemming(stemming) => Self::stem(stem::snowball(&stemming.stemmer_name)),
            TokenFilter::SpanishPluralStemming => Self::stem(rules::table("spanish_plural")),
            TokenFilter::Stempel => Self::stem(stempel::stem),
            TokenFilter::KStemming => Self::stem(kstem::stem),
            // The output is flat already.
            TokenFilter::FlattenGraph => Self::Stream(Box::new(|stream| stream)),
        }
    }
}

/// The replacement text of a Java regular expression for the `fancy_regex` crate. Java takes as many
/// digits after a `$` as make a group that the pattern, with `groups` groups, has. A backslash
/// makes the character after it plain.
fn template(replacement: &str, groups: usize) -> String {
    let (mut template, mut rest) = (String::new(), replacement.chars().peekable());
    while let Some(c) = rest.next() {
        match (c, rest.peek()) {
            ('$', Some('{')) => template.push('$'),
            ('$', Some(digit)) if digit.is_ascii_digit() => {
                let (mut group, mut digits) = (0, 0);
                while let Some(digit) = rest.peek().and_then(|c| c.to_digit(10)).and_then(|digit| usize::try_from(digit).ok()) {
                    if digits > 0 && group * 10 + digit >= groups {
                        break;
                    }
                    (group, digits) = (group * 10 + digit, digits + 1);
                    rest.next();
                }
                template.push_str(&format!("${{{group}}}"));
            }
            (c, _) => {
                let plain = if c == '\\' { rest.next() } else { Some(c) };
                template.extend(plain.into_iter().flat_map(|c| if c == '$' { vec!['$', '$'] } else { vec![c] }));
            }
        }
    }
    template
}

/// Lucene's `ShingleFilter` without unigrams: the terms of `sizes` adjacent tokens joined by a
/// space, stacked on the position of the first. A `_` stands for each removed token. A shingle
/// spans the positions of the shorter shingles stacked with it, and its own.
fn shingles(stream: &Stream, sizes: std::ops::RangeInclusive<usize>) -> Vec<Token> {
    let fillers = |gap: u32, at: usize| {
        let filler = Token { term: "_".to_owned(), start: at, end: at, ..Token::default() };
        std::iter::repeat_n((filler, true), tokenize::size(i32::try_from(gap).unwrap_or(i32::MAX)).min(sizes.end() - 1))
    };
    let behind_gap = |token: &Token| fillers(token.position_increment.saturating_sub(1), token.start).chain([(token.clone(), false)]);
    let padded: Vec<(Token, bool)> = stream.tokens.iter().flat_map(behind_gap).chain(fillers(stream.end_gap, stream.end)).collect();
    let mut out = Vec::new();
    for start in 0..padded.len() {
        let before = out.len();
        for window in sizes.clone().filter_map(|length| padded.get(start..start + length)) {
            let (Some((first, _)), Some((last, _))) = (window.first(), window.last()) else { continue };
            if window.iter().any(|(_, filler)| !filler) {
                let term = window.iter().map(|(token, _)| token.term.as_str()).collect::<Vec<_>>().join(" ");
                let position_length = u32::try_from(window.len() + 1 - sizes.start()).unwrap_or(1).max(1);
                out.push(Token {
                    term,
                    position_increment: u32::from(out.len() == before),
                    position_length,
                    end: last.end,
                    ..first.clone()
                });
            }
        }
    }
    out
}

/// A text after character filters, with where each of its bytes comes from in the original.
pub(crate) struct Mapped {
    pub text: String,
    /// For every byte of `text` and for its end: the byte of the original text it stands for.
    offsets: Vec<usize>,
}

impl Mapped {
    pub(crate) fn identity(text: &str) -> Self {
        Self { text: text.to_owned(), offsets: (0..=text.len()).collect() }
    }

    pub(crate) fn source(&self, offset: usize) -> usize {
        self.offsets.get(offset).or(self.offsets.last()).copied().unwrap_or(0)
    }

    /// Applies one more filter. A filter gives the pieces of its output, each with the byte of
    /// its input that the piece replaces.
    pub(crate) fn then(self, filter: &CharFilter) -> Self {
        if let CharFilter::HtmlStrip(strip) = filter {
            let kept = strip.ignored_tags.as_ref().map_or(&[][..], |tags| tags.0.as_slice());
            let (text, offsets) = html_strip::strip(&self.text, kept);
            return Self { text, offsets: offsets.into_iter().map(|at| self.source(at)).collect() };
        }
        let mut next = Self { text: String::new(), offsets: Vec::new() };
        for (at, piece) in pieces(filter, &self.text) {
            next.offsets.extend(std::iter::repeat_n(self.source(at), piece.len()));
            next.text.push_str(&piece);
        }
        next.offsets.push(self.source(self.text.len()));
        next
    }
}

/// The pieces of what a character filter makes of `text`, each with the byte of `text` it replaces.
fn pieces(filter: &CharFilter, text: &str) -> Vec<(usize, String)> {
    let unchanged =
        |from: usize, to: usize| text.get(from..to).unwrap_or_default().char_indices().map(move |(at, c)| (from + at, c.to_string()));
    let mut pieces = Vec::new();
    match filter {
        CharFilter::Persian => {
            pieces.extend(text.char_indices().map(|(at, c)| (at, if c == '\u{200c}' { " ".to_owned() } else { c.to_string() })))
        }
        CharFilter::IcuNormalize => pieces.extend(normalize::pieces(Form::NfkcCasefold, text)),
        // `MappingCharFilter`: the longest key that matches wins.
        CharFilter::Mapping(mapping) => {
            let mut at = 0;
            while let Some(rest) = text.get(at..).filter(|rest| !rest.is_empty()) {
                let next = rest.chars().next().map_or(1, char::len_utf8);
                let longest = mapping.mappings.0.iter().filter(|(key, _)| rest.starts_with(key.as_str())).max_by_key(|(key, _)| key.len());
                let (length, replacement) =
                    longest.map_or((next, rest.get(..next).unwrap_or_default()), |(key, to)| (key.len(), to.as_str()));
                // Each unit stands for the unit of the key at its place, or for the last one.
                let key = Units::of(rest.get(..length).unwrap_or_default());
                let last = key.at(length).saturating_sub(1);
                let mut unit = 0;
                for c in replacement.chars() {
                    pieces.push((at + key.byte(unit.min(last)), c.to_string()));
                    unit += c.len_utf16();
                }
                at += length;
            }
        }
        // Handled as a whole in `Mapped::then`.
        CharFilter::HtmlStrip(_) => pieces.extend(unchanged(0, text.len())),
    }
    pieces
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    /// Replacements in `12-34` as Java makes them.
    #[rstest::rstest]
    #[case("$2$1", "3412")]
    #[case("$0x", "12-34x")]
    #[case("$11$01", "12112")]
    #[case(r"\$1", "$1")]
    #[case(r"a\\${b}", r"a\34")]
    fn a_replacement_means_what_it_means_in_java(#[case] replacement: &str, #[case] replaced: &str) {
        let pattern = Regex::new(r"(\d+)-(?<b>\d+)").unwrap();
        assert_eq!(pattern.replace("12-34", template(replacement, pattern.captures_len())), replaced);
    }

    /// Tokens of a custom analyzer as Lucene gives them, with byte offsets.
    #[rstest::rstest]
    // A `_` stands for a removed word, also behind the last token.
    #[case(
        doc! {"tokenizer": {"type": "standard"}, "tokenFilters": [{"type": "stopword", "tokens": ["the"]}, {"type": "shingle", "minShingleSize": 2, "maxShingleSize": 2}]},
        "big the dog the",
        &["big _|1|0|8", "_ dog|1|8|11", "dog _|1|8|15"]
    )]
    // A character of a replacement stands for the one at its place, or for the last one replaced.
    #[case(
        doc! {"tokenizer": {"type": "nGram", "minGram": 1, "maxGram": 1}, "charFilters": [{"type": "mapping", "mappings": {"ab": "xyz", "c": ""}}]},
        "abcd",
        &["x|1|0|1", "y|1|1|1", "z|1|1|3", "d|1|3|4"]
    )]
    fn a_custom_analyzer_gives_the_tokens_of_lucene(#[case] mut definition: bson::Document, #[case] text: &str, #[case] expected: &[&str]) {
        definition.insert("name", "custom");
        let definition = crate::bsonx::from_document(&crate::bsonx::Context::root(), &definition).unwrap();
        let tokens = crate::analysis::Analyzer::custom(&definition).analyze(text);
        let written: Vec<_> = tokens.iter().map(|t| format!("{}|{}|{}|{}", t.term, t.position_increment, t.start, t.end)).collect();
        assert_eq!(written, expected);
    }

    /// Lucene 10.4's terms, increments and position lengths.
    #[rstest::rstest]
    #[case(bson::bson!([{"type": "shingle", "minShingleSize": 2, "maxShingleSize": 3}]), "quick brown fox", "quick brown|1|1 quick brown fox|0|2 brown fox|1|1")]
    #[case(bson::bson!([{"type": "nGram", "minGram": 2, "maxGram": 2}, {"type": "shingle", "minShingleSize": 2, "maxShingleSize": 4}]), "fox", "fo ox|1|1")]
    #[case(
        bson::bson!([{"type": "nGram", "minGram": 2, "maxGram": 2}, {"type": "shingle", "minShingleSize": 2, "maxShingleSize": 4}]),
        "quick",
        "qu ui|1|1 qu ui ic|0|2 qu ui ic ck|0|3 ui ic|1|1 ui ic ck|0|2 ic ck|1|1"
    )]
    fn a_shingle_spans_the_positions_of_the_shorter_ones(#[case] filters: bson::Bson, #[case] text: &str, #[case] expected: &str) {
        let definition = doc! {"name": "custom", "tokenizer": {"type": "standard"}, "tokenFilters": filters};
        let definition = crate::bsonx::from_document(&crate::bsonx::Context::root(), &definition).unwrap();
        let tokens = crate::analysis::Analyzer::custom(&definition).analyze(text);
        let written: Vec<_> = tokens.iter().map(|t| format!("{}|{}|{}", t.term, t.position_increment, t.position_length)).collect();
        assert_eq!(written.join(" "), expected);
    }
}
