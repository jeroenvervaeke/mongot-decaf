//! The query tree that operators build. `rewrite.rs` simplifies it and `search.rs` evaluates it.

use std::sync::OnceLock;

use crate::java::number;

use super::{DocId, Expression, FieldName, Matches, Predicate, Span, TermPattern};

/// How a clause of a boolean query takes part in matching and scoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Occur {
    Should,
    Must,
    /// Required like `Must`, without a part in the score.
    Filter,
    MustNot,
}

/// How the scores of the embedded documents of one parent become the score of the parent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Aggregate {
    #[default]
    Sum,
    Maximum,
    Minimum,
    Mean,
}

impl Aggregate {
    /// `org.apache.lucene.search.join.ScoreMode`.
    pub fn mode(self) -> &'static str {
        match self {
            Self::Sum => "Total",
            Self::Maximum => "Max",
            Self::Minimum => "Min",
            Self::Mean => "Avg",
        }
    }
}

/// What is known of a query that its terms and clauses do not show.
#[derive(Debug, Clone, PartialEq)]
pub enum Label {
    /// A clause of a `compound`, such as `must[0]`.
    Clause(String),
    /// The terms that a pattern selects from a field.
    Pattern(MultiTerm, FieldName, String),
    /// A `TermAutomatonQuery`.
    Automaton,
    /// The range with one value of an `equals`, which is no range to Lucene.
    Equals,
    /// A query as Lucene has it, without others inside.
    Leaf(Box<Leaf>),
    Wrapper(Wrapper),
    /// The query with another one for the same documents next to it.
    OrElse(OrElse, Box<Query>),
}

/// What a query is to Lucene.
#[derive(Debug, Clone)]
pub struct Leaf {
    /// The simple name of its class.
    pub class: &'static str,
    /// The arguments explain shows; `None` for a class it has no specification for.
    pub args: Option<bson::Document>,
    /// `Query.toString`.
    pub text: String,
    /// What it rewrites to, if it does.
    pub rewritten: Option<Query>,
}

/// Lucene compares the encoded values of a query, so a NaN bound equals itself.
impl PartialEq for Leaf {
    fn eq(&self, other: &Self) -> bool {
        let bytes = |args: &Option<bson::Document>| args.as_ref().map(|args| args.to_vec().ok());
        (self.class, &self.text, &self.rewritten) == (other.class, &other.text, &other.rewritten)
            && (self.args == other.args || bytes(&self.args) == bytes(&other.args))
    }
}

/// How a vector search searched, for what explain shows of it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Knn {
    /// The path of the vectors.
    pub path: String,
    /// The filter it ran with.
    pub filter: Option<Box<Query>>,
    /// What an approximate search did.
    pub approximate: Option<Approximate>,
}

/// What an approximate vector search did, for the segment stats of explain.
#[derive(Debug, Clone, PartialEq)]
pub struct Approximate {
    pub candidates: usize,
    /// The documents of the candidates it found.
    pub found: Vec<DocId>,
}

/// Queries around another one that match and score as that one does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wrapper {
    /// `MultiTermQueryConstantScoreBlendedWrapper`.
    Blended,
    DisableBulkScorer,
    /// `WrappedQuery`: an operator of an explained query, with its path inside its compound.
    Operator(Option<String>),
    /// `ScoreDetailsWrappedQuery`.
    ScoreDetails,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrElse {
    /// `IndexOrDocValuesQuery`.
    DocValues,
    /// `NullnessAwareIndexSortRangeQuery`: the range on the index sort, and its fallback.
    IndexSort,
}

/// The number of documents a term scores with, when it is not its own. Queries that differ in
/// only this are equal, as they are to Lucene.
#[derive(Debug, Default, Clone, Copy)]
pub struct DocFreq(pub Option<usize>);

impl PartialEq for DocFreq {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// Lucene's multi-term queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiTerm {
    /// From one term to another, written as Lucene writes it: `[a TO b}`.
    Range,
    /// Within this many edits, with a shared prefix of this many characters.
    Fuzzy(u32, u32),
    /// The same terms as `Fuzzy`, at a constant score (`AutocompleteQueryFactory.fuzzyQueryFor`).
    Automaton(u32, u32),
    Prefix,
    Regexp,
    Wildcard,
}

/// A query tree. Operators build it; [`Query::run`] and [`Query::top`] evaluate it.
#[derive(Debug, Clone, PartialEq)]
pub enum Query {
    MatchAll,
    /// Terms of a field that score as one term: a `TermQuery`, or a `SynonymQuery` for several.
    /// A given document frequency replaces their own in the score, as Lucene's
    /// `BlendedTermQuery` does for the expansions of a fuzzy term.
    Terms(FieldName, Vec<String>, DocFreq),
    /// The terms of a field that a pattern selects, at a constant score (`WildcardQuery`,
    /// `RegexpQuery`, `PrefixQuery`). They are looked up when the query is planned.
    Matching(FieldName, TermPattern),
    /// Terms of a field at relative positions, within a slop (`PhraseQuery`, or
    /// `MultiPhraseQuery` when a position accepts several terms).
    Phrase(FieldName, Vec<(u32, Vec<String>)>, u32),
    /// Any reading of a series of stretches that each have alternative term sequences
    /// (`TermAutomatonQuery`).
    Graph(FieldName, Vec<Vec<Vec<String>>>),
    /// A span query.
    Span(Span),
    /// The sum of the clauses (`BooleanQuery`). Without clauses it matches nothing.
    Boolean(Vec<(Occur, Query)>),
    Boost(Box<Query>, f32),
    /// Every match scores the boost in effect, 1 by default (`ConstantScoreQuery`).
    Constant(Box<Query>),
    /// The value of an expression over the score and the numbers of the document; a negative
    /// value scores 0 (`FunctionScoreQuery`).
    Function(Box<Query>, Expression),
    /// The documents with a value at a path that satisfies a predicate. All but `Near` score
    /// the boost in effect.
    Typed(String, Predicate),
    /// What a vector search found: documents in document order, with their scores, how many there
    /// were before the cut to the best, and how it searched.
    Nearest(Matches, usize, Box<Knn>),
    /// A `BooleanQuery` that needs at least this many of its `Should` clauses to match.
    AtLeast(u32, Vec<(Occur, Query)>),
    /// The best of the queries plus the others times a tie breaker (`DisjunctionMaxQuery`).
    DisMax(Vec<Query>, f32),
    /// The documents that have a path the index covers, at a constant score.
    Exists(String),
    /// The parents of the embedded documents at a path that match (`ToParentBlockJoinQuery`).
    /// Every document a match is embedded in gets a score, so the query works at any depth.
    Embedded(String, Box<Query>, Aggregate),
    /// A query with what explain, highlighting and score details say about it.
    Labeled(Label, Box<Query>),
    /// The embedded documents whose ancestor at a path matches, or whose root document matches
    /// when there is no path, with the score of that ancestor (`ToChildBlockJoinQuery`).
    Descendants(Option<String>, Box<Query>),
}

impl Query {
    pub const NONE: Self = Self::Boolean(Vec::new());

    pub fn term(field: &FieldName, term: &str) -> Self {
        Self::Terms(field.clone(), vec![term.to_owned()], DocFreq(None))
    }

    /// One query as is, several as a boolean query with the same `occur`.
    pub fn compose(mut queries: Vec<Query>, occur: Occur) -> Self {
        match queries.pop() {
            Some(only) if queries.is_empty() => only,
            last => Self::Boolean(queries.into_iter().chain(last).map(|q| (occur, q)).collect()),
        }
    }

    pub fn boosted(self, boost: f32) -> Self {
        Self::Boost(Box::new(self), boost)
    }

    pub fn constant(self) -> Self {
        if matches!(self, Self::Constant(_)) { self } else { Self::Constant(Box::new(self)) }
    }

    pub fn labeled(self, label: Label) -> Self {
        Self::Labeled(label, Box::new(self))
    }

    pub fn wrapped(wrapper: Wrapper, query: Self) -> Self {
        query.labeled(Label::Wrapper(wrapper))
    }

    /// This query as Lucene has it.
    pub fn leaf(self, class: &'static str, args: Option<bson::Document>, text: String) -> Self {
        self.labeled(Label::Leaf(Box::new(Leaf { class, args, text, rewritten: None })))
    }

    /// This query, which Lucene rewrites to another one if that is given.
    pub fn rewriting_to(mut self, rewritten: Option<Self>) -> Self {
        if let Self::Labeled(Label::Leaf(leaf), _) = &mut self {
            leaf.rewritten = rewritten;
        }
        self
    }

    /// A boolean query, with the least number of optional clauses that have to match.
    pub fn at_least(minimum: u32, clauses: Vec<(Occur, Self)>) -> Self {
        if minimum == 0 { Self::Boolean(clauses) } else { Self::AtLeast(minimum, clauses) }
    }

    /// The clauses of a boolean query, with the least number of optional ones.
    pub fn clauses(&self) -> Option<(u32, &[(Occur, Self)])> {
        match self {
            Self::Boolean(clauses) => Some((0, clauses)),
            Self::AtLeast(minimum, clauses) => Some((*minimum, clauses)),
            _ => None,
        }
    }

    pub(super) fn into_clauses(self) -> Result<(u32, Vec<(Occur, Self)>), Self> {
        match self {
            Self::Boolean(clauses) => Ok((0, clauses)),
            Self::AtLeast(minimum, clauses) => Ok((minimum, clauses)),
            other => Err(other),
        }
    }

    /// Whether it is of a Lucene class.
    pub fn is(&self, class: &str) -> bool {
        matches!(self, Self::Labeled(Label::Leaf(leaf), _) if leaf.class == class)
    }

    /// The error for a query with more clauses than the server allows (`IndexSearcher.TooManyClauses`).
    pub fn too_many_clauses(most: usize) -> String {
        format!("query has expanded into too many sub-queries internally: maxClauseCount is set to {most}")
    }

    /// The number of queries without clauses in this one, as Lucene counts them. Fails when one
    /// query has more than `most` clauses, or a boost that is no number.
    pub fn count_leaves(&self, most: usize) -> Result<usize, String> {
        match self {
            Self::Boolean(clauses) | Self::AtLeast(_, clauses) if clauses.len() > most => Err(Self::too_many_clauses(most)),
            Self::Boolean(clauses) | Self::AtLeast(_, clauses) => clauses.iter().map(|(_, query)| query.count_leaves(most)).sum(),
            Self::DisMax(queries, _) => queries.iter().map(|query| query.count_leaves(most)).sum(),
            Self::Span(span) => Ok(span.leaves()),
            // What Lucene has as one query, whatever stands for it here.
            Self::Labeled(Label::Leaf(_), span) if matches!(span.as_ref(), Self::Span(_)) => span.count_leaves(most),
            // The rewrite of the doc values side of a set of terms, a `MultiTermQueryDocValuesWrapper`,
            // shows nothing to the visitor that counts.
            Self::Labeled(Label::OrElse(OrElse::DocValues, values), query) if matches!(values.as_ref(), Self::Constant(set) if set.is("TermInSetQuery")) => {
                query.count_leaves(most)
            }
            Self::Labeled(Label::Leaf(_) | Label::Automaton, _) => Ok(1),
            Self::Labeled(Label::OrElse(_, other), query) => Ok(query.count_leaves(most)? + other.count_leaves(most)?),
            Self::Labeled(Label::Pattern(kind, ..), _) if !matches!(kind, MultiTerm::Fuzzy(..)) => Ok(1),
            // Lucene makes one boost of boosts in each other, and checks it.
            Self::Boost(query, boost) => {
                let (mut query, mut product) = (query, *boost);
                while let Self::Boost(inner, own) = query.as_ref() {
                    (query, product) = (inner, product * own);
                }
                if product.is_finite() {
                    query.count_leaves(most)
                } else {
                    Err(format!("boost must be a positive float, got {}", number(product)))
                }
            }
            Self::Labeled(_, query)
            | Self::Constant(query)
            | Self::Function(query, _)
            | Self::Embedded(_, query, _)
            | Self::Descendants(_, query) => query.count_leaves(most),
            _ => Ok(1),
        }
    }
}

/// The most clauses a query may have (`IndexSearcher.setMaxClauseCount`), as the process was started.
pub static MAX_CLAUSES: OnceLock<usize> = OnceLock::new();

pub fn max_clauses() -> usize {
    MAX_CLAUSES.get().copied().unwrap_or(1024)
}

/// The text that terms scored as one have in the statistics (`SynonymQuery`).
pub fn scored_as(terms: &[String]) -> &str {
    if let [term] = terms { term } else { "synonym pseudo-term" }
}

impl Aggregate {
    /// `ToParentBlockJoinQuery`'s score of a parent from the scores of its matching children.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::as_conversions,
        reason = "Lucene combines the scores in double and narrows to float"
    )]
    pub fn of(self, scores: &[f64]) -> f32 {
        let combined = match self {
            Self::Sum => scores.iter().sum(),
            Self::Mean => scores.iter().sum::<f64>() / scores.len() as f64,
            Self::Maximum => scores.iter().copied().fold(f64::MIN, f64::max),
            Self::Minimum => scores.iter().copied().fold(f64::MAX, f64::min),
        };
        combined as f32
    }
}
