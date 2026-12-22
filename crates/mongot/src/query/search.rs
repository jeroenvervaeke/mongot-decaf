//! The `search` operator: a disjunction of the query terms, a phrase, or a phrase whose last
//! term is a prefix (`SearchQueryFactory`).

use serde::Deserialize;

use super::builder::{boolean_query, phrase_query, positions};
use super::options::{Bounded, NonEmpty, Path, Rule, Score, Valid};
use super::{Operator, Paths, disjunction};
use crate::bsonx::OneOrMore;
use crate::engine::{Engine, Occur, Query};

pub type Search = Valid<Options>;

#[derive(Debug, Deserialize)]
pub struct Options {
    score: Option<Score>,
    path: OneOrMore<Path>,
    query: OneOrMore<NonEmpty>,
    phrase: Option<Valid<PhraseOptions>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PhraseOptions {
    #[serde(default)]
    slop: Bounded<0, 100>,
    #[serde(default)]
    prefix: bool,
    max_expansions: Option<Bounded<0, 1000>>,
}

impl Rule for PhraseOptions {
    fn problem(&self) -> Option<&'static str> {
        let stray = self.max_expansions.is_some() && !self.prefix;
        stray.then_some("maxExpansions can only be present with prefix: true")
    }
}

impl Rule for Options {
    fn problem(&self) -> Option<&'static str> {
        let wildcard = self.path.0.iter().any(|path| matches!(path, Path::Wildcard(_)));
        wildcard.then_some("cannot have wildcards in path definition for this operator")
    }
}

impl Operator for Search {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let (score, paths, queries) = (self.0.score.as_ref(), &self.0.path.0, &self.0.query.0);
        disjunction(index, score, paths, queries, |field, text| {
            let tokens = super::search_field(index, field)?.0.analyze(text);
            let phrase = match &self.0.phrase {
                None => return Ok(boolean_query(field, &tokens, Occur::Should)),
                Some(Valid(phrase)) => phrase,
            };
            if !phrase.prefix {
                return phrase_query(index, field, &tokens, phrase.slop.0, "search phrase queries");
            }
            // The terms follow each other; the last one stands for the terms it is a prefix of.
            let mut terms: Vec<Vec<String>> = positions(&tokens).into_iter().map(|p| p.1).collect();
            let limit = phrase.max_expansions.map_or(50, |limit| limit.0);
            if let Some(prefix) = terms.pop().and_then(|mut last| last.pop()) {
                let expansions = index.terms(field, &prefix).map(|(term, _)| term.to_owned());
                let expansions = expansions.take_while(|term| term.starts_with(&prefix));
                terms.push(expansions.zip(0..limit).map(|(term, _)| term).collect());
            }
            terms.retain(|terms| !terms.is_empty());
            Ok(Some(Query::Phrase(field.clone(), (0..).zip(terms).collect(), phrase.slop.0)))
        })
    }

    fn paths(&self) -> Result<Paths, String> {
        super::paths_of(&self.0.path.0, self.0.score.as_ref())
    }
}
