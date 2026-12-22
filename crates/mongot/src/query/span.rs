//! The `span` operator: positions of terms relative to each other (`SpanQueryFactory`).

use serde::{Deserialize, Deserializer};

use super::options::{Bounded, Path, Score};
use super::term::Term;
use super::{Operator, Paths, disjunction};
use crate::engine::{self, Engine, FieldName, Label, Query};

/// One of the span types. Only the score of the outermost one is used.
#[derive(Debug, Deserialize)]
#[serde(rename = "$bsonx::Closed", rename_all = "camelCase")]
pub enum Span {
    Contains(Box<Contains>),
    First(Box<First>),
    Near(Near),
    Or(Or),
    Subtract(Box<Subtract>),
    Term(Term),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contains {
    score: Option<Score>,
    little: Span,
    big: Span,
    span_to_return: Returned,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Returned {
    Inner,
    Outer,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct First {
    score: Option<Score>,
    operator: Span,
    end_position_lte: Option<Bounded<1, { i32::MAX }>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Near {
    score: Option<Score>,
    #[serde(deserialize_with = "clauses")]
    clauses: Vec<Span>,
    #[serde(default)]
    slop: u32,
    #[serde(default)]
    in_order: bool,
}

#[derive(Debug, Deserialize)]
pub struct Or {
    score: Option<Score>,
    #[serde(deserialize_with = "clauses")]
    clauses: Vec<Span>,
}

#[derive(Debug, Deserialize)]
pub struct Subtract {
    score: Option<Score>,
    include: Span,
    exclude: Span,
}

fn clauses<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Span>, D::Error> {
    let clauses = Vec::deserialize(deserializer)?;
    if clauses.is_empty() { Err(serde::de::Error::custom("cannot be empty")) } else { Ok(clauses) }
}

impl Operator for Span {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let (score, span) = self.build(index)?;
        self.field()?;
        span.check(index)?;
        match score {
            None => Ok(Query::Span(span)),
            Some(boost @ Score::Boost(_)) if boost.paths().is_empty() => Score::apply(score, index, Query::Span(span)),
            Some(_) => Err("Only 'boost' score is allowed for a span query".to_owned()),
        }
    }

    fn kind(&self) -> Option<&'static str> {
        Some(match self {
            Self::Contains(_) => "spanContains",
            Self::First(_) => "spanFirst",
            Self::Near(_) => "spanNear",
            Self::Or(_) => "spanOr",
            Self::Subtract(_) => "spanSubtract",
            Self::Term(_) => "spanTerm",
        })
    }

    fn paths(&self) -> Result<Paths, String> {
        let (score, inner): (_, Vec<&Span>) = match self {
            Self::Contains(contains) => (&contains.score, vec![&contains.little, &contains.big]),
            Self::First(first) => (&first.score, vec![&first.operator]),
            Self::Near(near) => (&near.score, near.clauses.iter().collect()),
            Self::Or(or) => (&or.score, or.clauses.iter().collect()),
            Self::Subtract(subtract) => (&subtract.score, vec![&subtract.include, &subtract.exclude]),
            Self::Term(term) => return term.paths(),
        };
        let inner: Vec<Paths> = inner.into_iter().map(Operator::paths).collect::<Result<_, _>>()?;
        Ok(Paths::new(inner.into_iter().flat_map(|paths| paths.own), score.as_ref()))
    }
}

impl Span {
    /// The one field that all terms are in.
    fn field(&self) -> Result<Option<&FieldName>, String> {
        match self {
            Self::Contains(contains) => {
                let fields = [contains.big.field()?, contains.little.field()?];
                same(fields).map_err(|_several| "big and little not same field".to_owned())
            }
            Self::First(first) => first.operator.field(),
            Self::Near(Near { clauses, .. }) | Self::Or(Or { clauses, .. }) => {
                same(clauses.iter().map(Self::field).collect::<Result<Vec<_>, _>>()?)
            }
            Self::Subtract(subtract) => same([subtract.include.field()?, subtract.exclude.field()?]),
            Self::Term(term) => same(term.0.path.0.iter().map(|path| if let Path::Field(field) = path { Some(field) } else { None })),
        }
    }

    /// The score option of this span type and its engine query.
    fn build(&self, index: &Engine) -> Result<(Option<&Score>, engine::Span), String> {
        let one = |span: &Span| Ok::<_, String>(Box::new(span.build(index)?.1));
        let all = |clauses: &[Span]| clauses.iter().map(|clause| Ok(clause.build(index)?.1)).collect::<Result<Vec<_>, String>>();
        Ok(match self {
            Self::Contains(contains) => {
                let (big, little) = (one(&contains.big)?, one(&contains.little)?);
                let span = match contains.span_to_return {
                    Returned::Outer => engine::Span::Containing(big, little),
                    Returned::Inner => engine::Span::Within(big, little),
                };
                (contains.score.as_ref(), span)
            }
            Self::First(first) => {
                let end = first.end_position_lte.map_or(3, |end| end.0);
                (first.score.as_ref(), engine::Span::First(one(&first.operator)?, end))
            }
            Self::Near(near) if near.in_order => (near.score.as_ref(), engine::Span::Ordered(all(&near.clauses)?, near.slop)),
            Self::Near(near) => (near.score.as_ref(), engine::Span::Unordered(all(&near.clauses)?, near.slop)),
            Self::Or(or) => (or.score.as_ref(), engine::Span::Or(all(&or.clauses)?)),
            Self::Subtract(subtract) => (subtract.score.as_ref(), engine::Span::Not(one(&subtract.include)?, one(&subtract.exclude)?)),
            Self::Term(term) => {
                let options = &term.0;
                let patterns = Default::default();
                let single = |field: &FieldName, text: &str| options.single(index, field, text, &patterns);
                let query = disjunction(index, None, &options.path.0, &options.query.0, single)?;
                let mut spans = Vec::new();
                spans_of(index, query, &mut spans);
                let span = match <[engine::Span; 1]>::try_from(spans) {
                    Ok([term @ engine::Span::Term(..)]) => term,
                    Ok(one) => engine::Span::Or(one.into()),
                    Err(spans) => engine::Span::Or(spans),
                };
                (options.score.as_ref(), span)
            }
        })
    }
}

/// The field that all clauses have.
fn same<'s>(fields: impl IntoIterator<Item = Option<&'s FieldName>>) -> Result<Option<&'s FieldName>, String> {
    let mut fields = fields.into_iter();
    let first = fields.next().flatten();
    if fields.all(|field| field == first) { Ok(first) } else { Err("Clauses must have same field.".to_owned()) }
}

/// A span per term that a `term` query selects. A multi-term query is a `SpanOrQuery` of the
/// terms it matches (`SpanMultiTermQueryWrapper`).
fn spans_of(index: &Engine, query: Query, spans: &mut Vec<engine::Span>) {
    match query {
        Query::Terms(field, terms, _) => spans.extend(terms.into_iter().map(|term| engine::Span::Term(field.clone(), term))),
        Query::Matching(field, pattern) => {
            spans.extend(index.matching(&field, &pattern).map(|term| engine::Span::Term(field.clone(), term.to_owned())));
        }
        Query::Boolean(clauses) => clauses.into_iter().for_each(|(_, clause)| spans_of(index, clause, spans)),
        Query::Labeled(Label::Pattern(..), query) => {
            let mut terms = Vec::new();
            spans_of(index, *query, &mut terms);
            spans.push(engine::Span::Or(terms));
        }
        Query::Boost(query, _) | Query::Constant(query) | Query::Labeled(_, query) => spans_of(index, *query, spans),
        _ => {}
    }
}
