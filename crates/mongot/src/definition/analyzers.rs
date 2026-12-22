//! Custom analyzers of a search index: a tokenizer with optional character and token filters.

use std::collections::BTreeMap;

use super::pattern;
use super::rules::{Bounded, Check, NonEmptyList, NonNegative, NotBlank, Positive, Typed, model, repeats, rule, unless, yes};

rule!(
    /// The namespaces of the built-in analyzers are reserved.
    AnalyzerName(String = "String"),
    name => ["lucene.", "builtin.", "mongodb."].iter().find(|reserved| name.starts_with(**reserved))
        .map(|reserved| format!("cannot begin with {reserved}"))
);
rule!(
    Distinct(Vec<String> = "Vec<String>"),
    items => unless(!repeats(items.iter()), "cannot contain duplicate elements")
);
rule!(
    Replacements(BTreeMap<String, String> = "BTreeMap<String, String>"),
    mappings => match mappings.keys().next().map(String::as_str) {
        None => Some("cannot be empty"),
        Some("") => Some("cannot contain the empty string as a key"),
        Some(_) => None,
    }
);

model! {
    /// One entry of `analyzers`.
    pub struct CustomAnalyzer {
        pub name: AnalyzerName,
        pub char_filters: Option<Vec<Typed<CharFilter>>>,
        pub tokenizer: Typed<Tokenizer>,
        pub token_filters: Option<Vec<Typed<TokenFilter>>>,
    }

    pub enum Tokenizer {
        EdgeGram(Grams),
        Keyword,
        NGram(Grams),
        RegexCaptureGroup(RegexCaptureGroup),
        RegexSplit(RegexSplit),
        Standard(MaxTokenLength),
        UaxUrlEmail(MaxTokenLength),
        Whitespace(MaxTokenLength),
    }

    pub enum CharFilter {
        HtmlStrip(HtmlStrip),
        IcuNormalize,
        Mapping(Mapping),
        Persian,
    }

    pub enum TokenFilter {
        AsciiFolding(Folding),
        DaitchMokotoffSoundex(Folding),
        DoubleMetaphone(DoubleMetaphone),
        EdgeGram(GramsFilter),
        EnglishMinimalStemming,
        EnglishPossessive,
        FlattenGraph,
        IcuFolding,
        IcuNormalizer(IcuNormalizer),
        KeywordRepeat,
        KStemming,
        Length(Length),
        LimitTokenCount(LimitTokenCount),
        Lowercase,
        NGram(GramsFilter),
        PorterStemming,
        Regex(RegexReplace),
        RemoveDuplicates,
        Reverse,
        Shingle(Shingle),
        SnowballStemming(SnowballStemming),
        SpanishPluralStemming,
        Stempel,
        Stopword(Stopword),
        Trim,
        WordDelimiterGraph(WordDelimiterGraph),
    }

    /// The gram sizes of the `edgeGram` and `nGram` tokenizers.
    pub struct Grams {
        pub min_gram: NonNegative,
        pub max_gram: NonNegative,
    }

    pub struct RegexCaptureGroup {
        pub pattern: String,
        pub group: NonNegative,
    }

    pub struct RegexSplit { pub pattern: String }

    /// The option of the `standard`, `uaxUrlEmail` and `whitespace` tokenizers. The upper bound
    /// is Lucene's `MAX_TOKEN_LENGTH_LIMIT`.
    pub struct MaxTokenLength { pub max_token_length: Option<Bounded<1, 1_048_576>> }

    pub struct HtmlStrip { pub ignored_tags: Option<Distinct> }

    pub struct Mapping { pub mappings: Replacements }

    /// Whether a filter that rewrites tokens also emits the tokens it was given. When absent,
    /// `asciiFolding` omits them and the phonetic filters include them.
    pub enum OriginalTokens { Include, Omit }

    /// What a gram filter does with a token shorter than `minGram` or longer than `maxGram`.
    #[derive(Default)]
    pub enum TermNotInBounds { Include, #[default] Omit }

    #[derive(Default)]
    pub enum NormalizationForm { #[default] Nfc, Nfd, Nfkc, Nfkd }

    pub enum Matches { All, First }

    pub enum Stemmer {
        Arabic, Armenian, Basque, Catalan, Danish, Dutch, English, Estonian, Finnish, French,
        German, German2, Hungarian, Irish, Italian, Lithuanian, Norwegian, Porter, Portuguese,
        Romanian, Russian, Spanish, Swedish, Turkish,
    }

    /// The option of `asciiFolding` and `daitchMokotoffSoundex`.
    pub struct Folding { pub original_tokens: Option<OriginalTokens> }

    pub struct DoubleMetaphone {
        pub original_tokens: Option<OriginalTokens>,
        pub max_code_length: Option<Bounded<1, 8>>,
    }

    /// The options of the `edgeGram` and `nGram` token filters.
    pub struct GramsFilter {
        pub min_gram: NonNegative,
        pub max_gram: NonNegative,
        #[serde(default)]
        pub term_not_in_bounds: TermNotInBounds,
    }

    pub struct IcuNormalizer {
        #[serde(default)]
        pub normalization_form: NormalizationForm,
    }

    /// Both bounds have a value once the filter is read: 0 and 255 when not given.
    pub struct Length {
        pub min: Option<NonNegative>,
        pub max: Option<NonNegative>,
    }

    pub struct LimitTokenCount { pub max_token_count: Positive }

    pub struct RegexReplace {
        pub pattern: String,
        pub replacement: String,
        pub matches: Matches,
    }

    pub struct Shingle {
        pub min_shingle_size: Bounded<2, { i32::MAX }>,
        pub max_shingle_size: Bounded<2, { i32::MAX }>,
    }

    pub struct SnowballStemming { pub stemmer_name: Stemmer }

    pub struct Stopword {
        pub tokens: NonEmptyList<String>,
        #[serde(default = "yes")]
        pub ignore_case: bool,
    }

    /// An absent part has the reference's defaults: no protected words, and the delimiter
    /// options as [`DelimiterOptions`] reads them from an empty document.
    pub struct WordDelimiterGraph {
        pub protected_words: Option<ProtectedWords>,
        pub delimiter_options: Option<DelimiterOptions>,
    }

    pub struct ProtectedWords {
        pub words: Vec<NotBlank>,
        #[serde(default = "yes")]
        pub ignore_case: bool,
    }

    pub struct DelimiterOptions {
        #[serde(default = "yes")]
        pub generate_word_parts: bool,
        #[serde(default = "yes")]
        pub generate_number_parts: bool,
        #[serde(default)]
        pub concatenate_words: bool,
        #[serde(default)]
        pub concatenate_numbers: bool,
        #[serde(default)]
        pub concatenate_all: bool,
        #[serde(default)]
        pub preserve_original: bool,
        #[serde(default = "yes")]
        pub split_on_case_change: bool,
        #[serde(default = "yes")]
        pub split_on_numerics: bool,
        #[serde(default = "yes")]
        pub stem_english_possessive: bool,
        #[serde(default)]
        pub ignore_keywords: bool,
    }
}

/// What Lucene's filter does when the definition says nothing.
impl Default for DelimiterOptions {
    fn default() -> Self {
        Self {
            generate_word_parts: true,
            generate_number_parts: true,
            concatenate_words: false,
            concatenate_numbers: false,
            concatenate_all: false,
            preserve_original: false,
            split_on_case_change: true,
            split_on_numerics: true,
            stem_english_possessive: true,
            ignore_keywords: false,
        }
    }
}

impl Check for CharFilter {}

impl Check for Tokenizer {
    fn check(&mut self) -> Result<(), String> {
        match self {
            Self::EdgeGram(grams) | Self::NGram(grams) => in_order("minGram", grams.min_gram.0, "maxGram", grams.max_gram.0),
            Self::RegexSplit(regex) => pattern::group_count(&regex.pattern).map(drop),
            Self::RegexCaptureGroup(regex) => match pattern::group_count(&regex.pattern)? {
                groups if usize::try_from(regex.group.0).is_ok_and(|group| group > groups) => {
                    Err(format!("invalid group specified: pattern only has: {groups} capturing groups"))
                }
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    }
}

impl Check for TokenFilter {
    fn check(&mut self) -> Result<(), String> {
        match self {
            Self::EdgeGram(grams) | Self::NGram(grams) => in_order("minGram", grams.min_gram.0, "maxGram", grams.max_gram.0),
            Self::Length(length) => {
                let min = length.min.get_or_insert(NonNegative(0)).0;
                // 255 is not something the user wrote, so "min > max" would confuse.
                if length.max.is_none() && min > 255 {
                    let problem = "max must be explicitly defined when min is greater than 255";
                    return Err(problem.to_owned());
                }
                in_order("min", min, "max", length.max.get_or_insert(NonNegative(255)).0)
            }
            Self::Regex(regex) => pattern::group_count(&regex.pattern).map(drop),
            Self::Shingle(shingle) if shingle.min_shingle_size.0 > shingle.max_shingle_size.0 => {
                Err("minShingleSize must not be greater than maxShingleSize".to_owned())
            }
            _ => Ok(()),
        }
    }
}

fn in_order(low_name: &str, low: i32, high_name: &str, high: i32) -> Result<(), String> {
    if low > high {
        return Err(format!("{low_name} must not be greater than {high_name}"));
    }
    Ok(())
}
