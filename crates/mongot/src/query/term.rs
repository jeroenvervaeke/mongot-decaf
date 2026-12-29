//! Operators on single terms: `term`, `wildcard` and `regex` (`TermQueryFactory`,
//! `TermLevelQueryFactory`).

use std::cell::RefCell;
use std::ops::Bound;

use serde::Deserialize;

use super::options::{Bounded, NonEmpty, Path, Rule, Score, Valid};
use super::{Operator, Paths, disjunction, paths_of, regexp};
use crate::bsonx::OneOrMore;
use crate::engine::{Automaton, Engine, FieldName, Label, MultiTerm, Query, TermPattern, fuzzy_query};

/// How a query string selects terms.
#[derive(Debug, Clone, Copy)]
pub enum Pattern {
    Prefix,
    /// `*` stands for any characters, `?` for one.
    Wildcard,
    Regex,
}

impl Pattern {
    /// The terms of `field` that `text` selects, at a constant score.
    pub fn query(self, field: &FieldName, text: &str) -> Result<Query, String> {
        Ok(self.labeled(field, text, self.terms(text)?))
    }

    fn labeled(self, field: &FieldName, text: &str, terms: TermPattern) -> Query {
        let kind = match self {
            Self::Prefix => MultiTerm::Prefix,
            Self::Wildcard => MultiTerm::Wildcard,
            Self::Regex => MultiTerm::Regexp,
        };
        Query::Matching(field.clone(), terms).labeled(Label::Pattern(kind, field.clone(), text.to_owned()))
    }

    /// The terms that `text` selects.
    pub fn terms(self, text: &str) -> Result<TermPattern, String> {
        TermPattern::new(match self {
            Self::Prefix => Automaton::concatenation([&Automaton::word(text), &Automaton::any_word()])?,
            Self::Wildcard => wildcard(text)?,
            Self::Regex => regexp::parse(text)?,
        })
    }
}

/// Keeps the last pattern of an operator, which is often for many fields. Making one takes long.
#[derive(Default)]
pub(super) struct Patterns(RefCell<Option<(String, TermPattern)>>);

impl Patterns {
    /// `Pattern::query`. All patterns have to be of one kind.
    fn query(&self, pattern: Pattern, field: &FieldName, text: &str) -> Result<Query, String> {
        let mut last = self.0.borrow_mut();
        let terms = match last.take().filter(|(own, _)| own == text) {
            Some((_, terms)) => terms,
            None => pattern.terms(text)?,
        };
        *last = Some((text.to_owned(), terms.clone()));
        Ok(pattern.labeled(field, text, terms))
    }
}

/// `WildcardQuery.toAutomaton`: a backslash makes the next character literal.
fn wildcard(text: &str) -> Result<Automaton, String> {
    let (mut parts, mut characters) = (Vec::new(), text.chars());
    while let Some(character) = characters.next() {
        parts.push(match character {
            '*' => Automaton::any_word(),
            '?' => Automaton::any_character(),
            '\\' => Automaton::word(&characters.next().unwrap_or(character).to_string()),
            _ => Automaton::word(&character.to_string()),
        });
    }
    Automaton::concatenation(&parts)
}

/// The terms between two others, as `[a TO b]` writes them: a square bracket includes its term
/// and `*` is no bound.
#[derive(Debug, Clone, PartialEq)]
pub struct TermRange {
    /// The text with its terms normalized.
    pub text: String,
    pub bounds: (Bound<String>, Bound<String>),
}

impl TermRange {
    pub fn parse(text: &str, normalize: impl Fn(&str) -> Result<String, String>) -> Result<Self, String> {
        let inner = text.len().checked_sub(1).and_then(|end| text.get(1..end));
        let (from, to) = inner.and_then(|inner| inner.split_once(" TO ")).ok_or_else(|| format!("Encountered \"{text}\""))?;
        let bound = |term: &str, included| match term.trim() {
            "*" => Ok(("*".to_owned(), Bound::Unbounded)),
            term => normalize(term).map(|term| (term.clone(), if included { Bound::Included(term) } else { Bound::Excluded(term) })),
        };
        let (open, close) = (text.starts_with('['), text.ends_with(']'));
        let ((from, lower), (to, upper)) = (bound(from, open)?, bound(to, close)?);
        let text = format!("{}{from} TO {to}{}", if open { '[' } else { '{' }, if close { ']' } else { '}' });
        Ok(Self { text, bounds: (lower, upper) })
    }
}

pub type Term = Valid<TermOptions>;

#[derive(Debug, Deserialize)]
pub struct TermOptions {
    pub(super) score: Option<Score>,
    pub(super) path: OneOrMore<Path>,
    pub(super) query: OneOrMore<NonEmpty>,
    fuzzy: Option<TermFuzzy>,
    #[serde(default)]
    prefix: bool,
    #[serde(default)]
    regex: bool,
    #[serde(default)]
    wildcard: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TermFuzzy {
    max_edits: Option<Bounded<0, 2>>,
    prefix_length: Option<u32>,
    max_expansions: Option<Bounded<1, { i32::MAX }>>,
}

impl Rule for TermOptions {
    fn problem(&self) -> Option<&'static str> {
        let options = [self.fuzzy.is_some(), self.prefix, self.regex, self.wildcard];
        if self.path.0.iter().any(|path| matches!(path, Path::Wildcard(_))) {
            Some("cannot have wildcards in path definition for this operator")
        } else {
            (options.iter().filter(|option| **option).count() > 1).then_some("only one of [fuzzy, prefix, regex, wildcard] may be present")
        }
    }
}

impl Operator for Term {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let options = &self.0;
        let patterns = Patterns::default();
        let single = |field: &FieldName, text: &str| options.single(index, field, text, &patterns);
        lenient(disjunction(index, options.score.as_ref(), &options.path.0, &options.query.0, single))
    }

    fn kind(&self) -> Option<&'static str> {
        let TermOptions { fuzzy, prefix, regex, wildcard, .. } = &self.0;
        let kinds = [(fuzzy.is_some(), "term_fuzzy"), (*prefix, "term_prefix"), (*regex, "term_regex"), (*wildcard, "term_wildcard")];
        kinds.into_iter().find_map(|(set, kind)| set.then_some(kind))
    }

    fn paths(&self) -> Result<Paths, String> {
        paths_of(&self.0.path.0, self.0.score.as_ref())
    }
}

impl TermOptions {
    /// The query for one query string on one field, without the `score` option.
    pub(super) fn single(&self, index: &Engine, field: &FieldName, text: &str, patterns: &Patterns) -> Result<Option<Query>, String> {
        let text = super::search_field(index, field)?.0.normalize(text)?;
        let pattern = [(self.prefix, Pattern::Prefix), (self.regex, Pattern::Regex), (self.wildcard, Pattern::Wildcard)];
        match (&self.fuzzy, pattern.iter().find(|(set, _)| *set)) {
            (Some(fuzzy), _) => {
                let limits = (fuzzy.max_edits.map_or(2, |edits| edits.0), fuzzy.prefix_length.unwrap_or(0));
                let expansions = fuzzy.max_expansions.map_or(50, |expansions| expansions.0);
                let query = fuzzy_query(index, field, &text, limits.0, limits.1, expansions);
                Ok(Some(query.labeled(Label::Pattern(MultiTerm::Fuzzy(limits.0, limits.1), field.clone(), text))))
            }
            (None, Some((_, pattern))) => patterns.query(*pattern, field, &text).map(Some),
            (None, None) => Ok(Some(Query::term(field, &text))),
        }
    }
}

/// A query that a backslash makes invalid finds nothing, and is no error (`Type.LENIENT`).
fn lenient(query: Result<Query, String>) -> Result<Query, String> {
    query.or_else(|error| if error.starts_with(regexp::BAD_CLASS) { Ok(Query::NONE) } else { Err(error) })
}

/// The `wildcard` (`REGEX = false`) and `regex` operators: terms that match a pattern as a whole.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Matching<const REGEX: bool> {
    path: OneOrMore<Path>,
    query: OneOrMore<NonEmpty>,
    #[serde(default)]
    allow_analyzed_field: bool,
    score: Option<Score>,
}

impl<const REGEX: bool> Operator for Matching<REGEX> {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let patterns = Patterns::default();
        lenient(disjunction(index, self.score.as_ref(), &self.path.0, &self.query.0, |field, text| {
            let analyzer = super::search_field(index, field)?.0;
            if analyzer.name() != "lucene.keyword" && !self.allow_analyzed_field {
                return Err(format!("Field {field} is analyzed. Use a keyword analyzed field or set allowAnalyzedField to true."));
            }
            let pattern = if REGEX { Pattern::Regex } else { Pattern::Wildcard };
            patterns.query(pattern, field, &analyzer.normalize(text)?).map(Some)
        }))
    }

    fn paths(&self) -> Result<Paths, String> {
        paths_of(&self.path.0, self.score.as_ref())
    }
}
