//! The `phrase` operator: documents with the query terms in order (`PhraseQueryFactory`).

use serde::Deserialize;

use super::builder::{boost_exact_match, phrase_query, synonym_phrase};
use super::options::{NonEmpty, Path, Score};
use super::{Operator, Paths, disjunction};
use crate::bsonx::OneOrMore;
use crate::engine::{Engine, Query};

#[derive(Debug, Deserialize)]
pub struct Phrase {
    score: Option<Score>,
    path: OneOrMore<Path>,
    query: OneOrMore<NonEmpty>,
    #[serde(default)]
    slop: u32,
    synonyms: Option<NonEmpty>,
}

impl Operator for Phrase {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let (score, paths, queries) = (self.score.as_ref(), &self.path.0, &self.query.0);
        disjunction(index, score, paths, queries, |field, text| {
            let user = "phrase operator queries";
            let exact = phrase_query(index, field, &super::search_field(index, field)?.0.analyze(text), self.slop, user)?;
            match (&self.synonyms, exact) {
                (Some(NonEmpty(name)), Some(exact)) => {
                    let expanded = synonym_phrase(index, field, name, text, self.slop, user)?;
                    Ok(expanded.map(|expanded| boost_exact_match(expanded, exact)))
                }
                (_, exact) => Ok(exact),
            }
        })
    }

    fn paths(&self) -> Result<Paths, String> {
        super::paths_of(&self.path.0, self.score.as_ref())
    }
}
