//! The `compound` operator: clauses that must, must not or should match (`CompoundQueryFactory`).

use serde::Deserialize;

use super::options::{Boost, ConstantValue, Fraction, Rule, Score, Valid};
use super::{Nested, Operator, Paths};
use crate::bsonx::{OneOrMany, Raw};
use crate::engine::{Engine, Expression, Label, Occur, Query};

pub type Compound = Valid<Options>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    filter: Option<OneOrMany<Nested>>,
    must: Option<OneOrMany<Nested>>,
    must_not: Option<OneOrMany<Nested>>,
    should: Option<OneOrMany<Nested>>,
    score: Option<CompoundScore>,
    minimum_should_match: Option<u32>,
    #[serde(rename = "doesNotAffect")]
    _does_not_affect: Option<Raw>,
}

/// The score options of `compound`: those of every operator, and `dismax`.
#[derive(Debug, Deserialize)]
#[serde(rename = "$bsonx::OneKey", rename_all = "camelCase")]
enum CompoundScore {
    Boost(Valid<Boost>),
    Constant {
        value: ConstantValue,
    },
    Function(Expression),
    /// The best `should` clause counts in full, the others times the tie breaker.
    #[serde(rename_all = "camelCase")]
    Dismax {
        tie_breaker_score: Option<Fraction>,
    },
}

impl Options {
    fn clauses(&self) -> [(Occur, &[Nested]); 4] {
        let clauses =
            [(Occur::Filter, &self.filter), (Occur::Must, &self.must), (Occur::MustNot, &self.must_not), (Occur::Should, &self.should)];
        clauses.map(|(occur, clauses)| (occur, clauses.as_ref().map_or(&[][..], |clauses| &clauses.0)))
    }
}

impl Rule for Options {
    fn problem(&self) -> Option<&'static str> {
        let [filter, must, must_not, should] = [&self.filter, &self.must, &self.must_not, &self.should].map(Option::is_some);
        let dismax = matches!(self.score, Some(CompoundScore::Dismax { .. }));
        let shoulds = self.should.as_ref().map_or(0, |should| should.0.len());
        let minimum = self.minimum_should_match.and_then(|minimum| usize::try_from(minimum).ok());
        if !(filter || must || must_not || should) {
            Some("at least one of [filter, must, mustNot, should] must be present")
        } else if self.clauses().iter().all(|(_, clauses)| clauses.is_empty()) {
            Some("must have at least one clause")
        } else if dismax && !should {
            Some("should clause must not be empty when using dismax score")
        } else if dismax && (filter || must || must_not) {
            Some("cannot use dismax when must, mustNot, or filter is present")
        } else if minimum.is_some() && !should {
            Some("should clause must not be empty when using minimumShouldMatch")
        } else if minimum.is_some_and(|minimum| minimum > shoulds) {
            Some("minimumShouldMatch cannot be greater than number of should clauses")
        } else {
            None
        }
    }
}

impl Compound {
    /// The score option that other operators have too.
    fn score(&self) -> Option<Score> {
        match &self.0.score {
            Some(CompoundScore::Boost(boost)) => Some(Score::Boost(boost.clone())),
            Some(CompoundScore::Constant { value }) => Some(Score::Constant { value: value.clone() }),
            Some(CompoundScore::Function(function)) => Some(Score::Function(function.clone())),
            Some(CompoundScore::Dismax { .. }) | None => None,
        }
    }
}

impl Operator for Compound {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let mut clauses = Vec::new();
        for (occur, operators) in self.0.clauses() {
            let name = match occur {
                Occur::Filter => "filter",
                Occur::Must => "must",
                Occur::MustNot => "mustNot",
                Occur::Should => "should",
            };
            let clause = |(position, operator): (usize, &Nested)| {
                let label = if operators.len() == 1 { name.to_owned() } else { format!("{name}[{position}]") };
                Ok(operator.query(index)?.labeled(Label::Clause(label)))
            };
            let queries: Result<Vec<Query>, String> = operators.iter().enumerate().map(clause).collect();
            match (&self.0.score, queries?) {
                (Some(CompoundScore::Dismax { tie_breaker_score }), queries) if occur == Occur::Should && queries.len() > 1 => {
                    clauses.push((occur, Query::DisMax(queries, tie_breaker_score.map_or(1.0, |tie| tie.0))));
                }
                (_, queries) => clauses.extend(queries.into_iter().map(|query| (occur, query))),
            }
        }
        // Clauses that only exclude are taken from all documents.
        if clauses.iter().all(|(occur, _)| *occur == Occur::MustNot) {
            clauses.insert(0, (Occur::Filter, Query::MatchAll));
        }
        let query = match self.0.minimum_should_match.filter(|_| self.0.should.is_some()) {
            Some(minimum) if minimum > 0 => Query::AtLeast(minimum, clauses),
            _ => Query::Boolean(clauses),
        };
        Score::apply(self.score().as_ref(), index, query)
    }

    fn paths(&self) -> Result<Paths, String> {
        let paths: Vec<Paths> = self.children().into_iter().map(Operator::paths).collect::<Result<_, _>>()?;
        Ok(Paths::new(paths.into_iter().flat_map(Paths::all), self.score().as_ref()))
    }

    fn children(&self) -> Vec<&Nested> {
        self.0.clauses().iter().flat_map(|(_, clauses)| *clauses).collect()
    }
}
