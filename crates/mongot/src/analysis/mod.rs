//! Text analysis: a string in, the terms to index or to search for out.
//!
//! An analyzer is a pipeline: character filters rewrite the text, a tokenizer cuts it into
//! tokens, and steps rewrite, drop or add tokens. A stock analyzer is a row of `stock`; a custom
//! analyzer is built from its typed definition in `filters`.

mod autocomplete;
mod brazilian;
mod chinese;
mod cjk;
mod dictionary;
mod dutch;
mod filters;
mod german;
mod greek;
mod html_strip;
mod indic;
mod indonesian;
mod japanese;
mod korean;
mod kstem;
mod lattice;
mod morfologik;
mod normalize;
mod phonetic;
mod rules;
mod scanner;
pub mod sentences;
mod stem;
mod stempel;
mod stock;
mod thai;
mod tokenize;
mod word_delimiter;

use std::sync::Arc;

pub use autocomplete::Autocomplete;
pub use filters::lowercase;

use crate::definition::{CharFilter, CustomAnalyzer, Tokenizer};
use filters::Step;

/// One term of an analyzed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub term: String,
    /// The distance in positions from the previous token: 1 normally, more after removed
    /// tokens, 0 for a token stacked on the previous one.
    pub position_increment: u32,
    /// How many positions the token spans: more than 1 for a shingle or a concatenation that
    /// stands for several tokens (Lucene's `PositionLengthAttribute`).
    pub position_length: u32,
    /// The bytes of the analyzed text that the token comes from.
    pub start: usize,
    pub end: usize,
    /// Stemmers leave a keyword as it is (Lucene's `KeywordAttribute`).
    pub keyword: bool,
}

impl Default for Token {
    fn default() -> Self {
        Self { term: String::new(), position_increment: 0, position_length: 1, start: 0, end: 0, keyword: false }
    }
}

/// A stock or custom analyzer. Two analyzers are equal when they have the same name.
#[derive(Clone)]
pub struct Analyzer(Arc<Pipeline>);

struct Pipeline {
    name: String,
    char_filters: Vec<CharFilter>,
    source: Source,
    steps: Vec<Step>,
}

/// What cuts the text into tokens.
enum Source {
    /// A tokenizer of the definition language, with the compiled pattern of a pattern tokenizer.
    Defined(Tokenizer, Option<fancy_regex::Regex>),
    /// The tokenizer of a stock analyzer that a definition cannot name.
    Stock(fn(&str) -> Vec<Token>),
    /// A stock analyzer that is one piece. Its steps are only what normalizing a term takes.
    Whole(fn(&str) -> filters::Stream),
}

impl Analyzer {
    fn new(name: &str, char_filters: Vec<CharFilter>, source: Source, steps: Vec<Step>) -> Self {
        Self(Arc::new(Pipeline { name: name.to_owned(), char_filters, source, steps }))
    }

    fn defined(name: &str, char_filters: Vec<CharFilter>, tokenizer: Tokenizer, steps: Vec<Step>) -> Self {
        let pattern = tokenize::pattern(&tokenizer);
        Self::new(name, char_filters, Source::Defined(tokenizer, pattern), steps)
    }

    /// The stock analyzer with this name, such as `lucene.english`.
    pub fn stock(name: &str) -> Option<Self> {
        let (char_filters, source, steps) = stock::pipeline(name.strip_prefix("lucene.")?)?;
        Some(Self::new(name, char_filters, source, steps))
    }

    /// The analyzer that a definition describes.
    pub fn custom(definition: &CustomAnalyzer) -> Self {
        let char_filters = definition.char_filters.iter().flatten().map(|filter| filter.0.clone()).collect();
        let steps = definition.token_filters.iter().flatten().map(|filter| Step::from(&filter.0)).collect();
        Self::defined(&definition.name.0, char_filters, definition.tokenizer.0.clone(), steps)
    }

    /// The name of the analyzer in an index definition.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// The tokens of `text`.
    pub fn analyze(&self, text: &str) -> Vec<Token> {
        self.analyze_value(text).0
    }

    /// The tokens of one of the values of a field, and how many positions of removed tokens follow
    /// the last one, before the next value.
    pub fn analyze_value(&self, text: &str) -> (Vec<Token>, u32) {
        let mut filtered = filters::Mapped::identity(text);
        for filter in &self.0.char_filters {
            filtered = filtered.then(filter);
        }
        let (mut stream, steps): (filters::Stream, _) = match &self.0.source {
            Source::Defined(tokenizer, pattern) => {
                (tokenize::tokenize(tokenizer, pattern.as_ref(), &filtered.text).into(), self.0.steps.as_slice())
            }
            Source::Stock(tokenize) => (tokenize(&filtered.text).into(), self.0.steps.as_slice()),
            Source::Whole(analyze) => (analyze(&filtered.text), &[][..]),
        };
        // The steps count offsets as Lucene does, in UTF-16 units of the text.
        let units = Units::of(text);
        stream.end = units.at(text.len());
        for token in &mut stream.tokens {
            (token.start, token.end) = (units.at(filtered.source(token.start)), units.at(filtered.source(token.end)));
        }
        let mut stream = steps.iter().chain([&*TERM_LIMIT]).fold(stream, |stream, step| step.apply(stream));
        for token in &mut stream.tokens {
            (token.start, token.end) = (units.byte(token.start), units.byte(token.end));
        }
        (stream.tokens, stream.end_gap)
    }

    /// Lucene's `Analyzer.normalize`: what the analyzer does to a term that is not tokenized,
    /// such as a wildcard pattern. A stock analyzer applies its character rewrites. A custom one
    /// sends the term through all of its steps, which must leave exactly one token.
    pub fn normalize(&self, term: &str) -> Result<String, String> {
        self.normalized(term)?.ok_or_else(|| self.not_one("0", term))
    }

    /// [`Analyzer::normalize`] that gives `None` when a filter drops the term.
    fn normalized(&self, term: &str) -> Result<Option<String>, String> {
        if self.0.name == "lucene.ukrainian" {
            // The only analyzer of Lucene that does not say how to normalize.
            return Ok(Some(term.to_owned()));
        }
        let filtered = self.0.char_filters.iter().fold(filters::Mapped::identity(term), |text, filter| text.then(filter)).text;
        if self.0.name.starts_with("lucene.") {
            let rewrite = |term: String, step: &Step| if let Step::Each(rewrite) = step { rewrite(&term) } else { term };
            return Ok(Some(self.0.steps.iter().fold(filtered, rewrite)));
        }
        let whole = vec![Token { term: filtered, position_increment: 1, ..Token::default() }].into();
        let mut tokens = self.0.steps.iter().fold(whole, |stream, step| step.apply(stream)).tokens;
        let token = tokens.pop();
        if tokens.is_empty() { Ok(token.map(|token| token.term)) } else { Err(self.not_one("2+", term)) }
    }

    fn not_one(&self, count: &str, term: &str) -> String {
        let name = &self.0.name;
        format!(
            "The normalization token stream is expected to produce exactly 1 token, but got {count} for analyzer {name} and input \"{term}\""
        )
    }
}

/// The UTF-16 offsets of a text, which are its byte offsets when it is ASCII.
pub struct Units {
    /// For a text that is not ASCII: the unit offset of each byte, and the byte of each unit.
    tables: Option<(Vec<usize>, Vec<usize>)>,
}

impl Units {
    pub fn of(text: &str) -> Self {
        if text.is_ascii() {
            return Self { tables: None };
        }
        let (mut units, mut bytes) = (Vec::with_capacity(text.len() + 1), Vec::with_capacity(text.len() + 1));
        for (at, c) in text.char_indices() {
            units.extend(std::iter::repeat_n(bytes.len(), c.len_utf8()));
            bytes.extend(std::iter::repeat_n(at, c.len_utf16()));
        }
        units.push(bytes.len());
        bytes.push(text.len());
        Self { tables: Some((units, bytes)) }
    }

    pub fn at(&self, byte: usize) -> usize {
        self.tables.as_ref().map_or(byte, |(units, _)| units.get(byte).or(units.last()).copied().unwrap_or(0))
    }

    /// The byte of a unit offset; the start of the character for an offset inside it.
    fn byte(&self, unit: usize) -> usize {
        self.tables.as_ref().map_or(unit, |(_, bytes)| bytes.get(unit).or(bytes.last()).copied().unwrap_or(0))
    }
}

/// `lucene.standard`.
impl Default for Analyzer {
    fn default() -> Self {
        Self::defined("lucene.standard", Vec::new(), tokenize::stock("standard"), vec![Step::each(filters::lowercase)])
    }
}

impl PartialEq for Analyzer {
    fn eq(&self, other: &Self) -> bool {
        self.0.name == other.0.name
    }
}

impl std::fmt::Debug for Analyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.name)
    }
}

/// The reference's `TokenByteSizeFilter`: a term longer than Lucene's limit is dropped.
static TERM_LIMIT: std::sync::LazyLock<filters::Step> = std::sync::LazyLock::new(|| filters::Step::keep(|term| term.len() <= 32766));

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("lucene.english", "the fox of the", 2)]
    #[case("lucene.english", "the", 1)]
    #[case("lucene.cjk", "fox the", 1)]
    #[case("lucene.standard", "fox the", 0)]
    fn removed_words_at_the_end_keep_the_next_value_away(#[case] analyzer: &str, #[case] text: &str, #[case] gap: u32) {
        assert_eq!(Analyzer::stock(analyzer).unwrap().analyze_value(text).1, gap);
    }

    #[rstest::rstest]
    #[case("lucene.russian", "москва")]
    #[case("lucene.ukrainian", "Москва")]
    fn a_term_is_normalized_as_the_analyzer_says(#[case] analyzer: &str, #[case] normalized: &str) {
        assert_eq!(Analyzer::stock(analyzer).unwrap().normalize("Москва").as_deref(), Ok(normalized));
    }

    /// A development aid: analyzes the `analyzer<TAB>text` lines of the file `ANALYZE_IN` into
    /// `ANALYZE_OUT`, to compare analyzers with Lucene on a corpus. The analyzer is a stock name or
    /// the JSON definition of a custom one. With `ANALYZE_OFFSETS` set, the offsets are written too.
    #[test]
    #[ignore = "needs a corpus"]
    fn analyze_a_corpus() {
        let input = std::fs::read_to_string(std::env::var("ANALYZE_IN").unwrap()).unwrap();
        let with_offsets = std::env::var("ANALYZE_OFFSETS").is_ok();
        let mut out = String::new();
        for line in input.lines() {
            let (name, text) = line.split_once('\t').unwrap();
            let custom = |json: &str| {
                let definition = bson::Document::try_from(serde_json::from_str::<serde_json::Map<_, _>>(json).unwrap()).unwrap();
                Analyzer::custom(&crate::bsonx::from_document(&crate::bsonx::Context::root(), &definition).unwrap())
            };
            let analyzer = if name.starts_with('{') { custom(name) } else { Analyzer::stock(name).unwrap() };
            let tokens = analyzer.analyze(text);
            // Lucene counts offsets in UTF-16 units.
            let units = |byte: usize| text.get(..byte).map_or(0, |before| before.encode_utf16().count());
            let offsets = |t: &Token| if with_offsets { format!("|{}|{}", units(t.start), units(t.end)) } else { String::new() };
            let rendered: Vec<String> = tokens.iter().map(|t| format!("{}|{}{}", t.term, t.position_increment, offsets(t))).collect();
            out.push_str(&rendered.join("\t"));
            out.push('\n');
        }
        std::fs::write(std::env::var("ANALYZE_OUT").unwrap(), out).unwrap();
    }
}
