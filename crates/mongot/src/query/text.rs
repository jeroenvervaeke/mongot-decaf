//! The `text` operator: documents whose analyzed field contains the analyzed query terms
//! (`TextQueryFactory`).

use std::collections::BTreeSet;

use indexmap::IndexSet;
use serde::Deserialize;

use super::builder::{boolean_query, boost_exact_match, synonym_boolean, synonym_graph};
use super::options::{Fuzzy, NonEmpty, Path, Rule, Score, Valid};
use super::{Operator, Paths, disjunction};
use crate::bsonx::OneOrMore;
use crate::engine::{ANY, Engine, FieldName, IndexOptions, Label, Occur, Query, Stretch, max_clauses};

pub type Text = Valid<Options>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    fuzzy: Option<Fuzzy>,
    synonyms: Option<NonEmpty>,
    score: Option<Score>,
    path: OneOrMore<Path>,
    query: OneOrMore<NonEmpty>,
    match_criteria: Option<MatchCriteria>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum MatchCriteria {
    Any,
    All,
}

impl Rule for Options {
    fn problem(&self) -> Option<&'static str> {
        let both = self.fuzzy.is_some() && self.synonyms.is_some();
        both.then_some("at most one of [fuzzy, synonyms] may be present")
    }
}

impl Operator for Text {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let single = |field: &FieldName, text: &str| self.single(index, field, text).map(Some);
        let (score, paths, queries) = (self.0.score.as_ref(), &self.0.path.0, &self.0.query.0);
        disjunction(index, score, paths, queries, single)
    }

    fn paths(&self) -> Result<Paths, String> {
        super::paths_of(&self.0.path.0, self.0.score.as_ref())
    }
}

impl Text {
    /// The query for one query string on one field.
    fn single(&self, index: &Engine, field: &FieldName, text: &str) -> Result<Query, String> {
        let occur = match self.0.match_criteria {
            Some(MatchCriteria::All) => Occur::Must,
            _ => Occur::Should,
        };
        let (analyzer, options) = super::search_field(index, field)?;
        let tokens = analyzer.analyze(text);
        let exact = boolean_query(field, &tokens, occur).unwrap_or(Query::NONE);
        match (&self.0.fuzzy, &self.0.synonyms, self.0.match_criteria) {
            (Some(_), _, _) if tokens.len() > max_clauses() => Err(Query::too_many_clauses(max_clauses())),
            (Some(fuzzy), _, _) => {
                let terms = tokens.iter().map(|token| fuzzy.query(index, field, &token.term));
                Ok(Query::compose(terms.collect(), occur))
            }
            (None, None, _) => Ok(exact),
            // Without `matchCriteria`, synonyms keep the older behaviour of the reference: a
            // phrase in which every position accepts the term or one of its synonyms
            // (`TermAutomatonQuery` over the token stream, without position gaps).
            (None, Some(NonEmpty(name)), None) => {
                let graph = synonym_graph(index, field, name, text)?;
                if graph.is_empty() {
                    let problem = "query analyzed to zero tokens; query must contain non stop words";
                    return Err(problem.into());
                }
                // Lucene numbers the terms as it meets them, and has those of a position in that order.
                let order: IndexSet<String> = graph.iter().flat_map(|stretch| &stretch.paths).flatten().cloned().collect();
                let distinct = |stretch: Stretch| {
                    let mut paths = Vec::from_iter(BTreeSet::from_iter(stretch.paths));
                    paths.sort_by_key(|path| path.iter().map(|term| order.get_index_of(term)).collect::<Vec<_>>());
                    paths
                };
                let graph: Vec<Vec<Vec<String>>> = graph.into_iter().map(distinct).collect();
                type Word = fn(&Vec<String>) -> Option<&String>;
                let any = |stretch: Option<&Vec<Vec<String>>>, word: Word| {
                    stretch.is_some_and(|paths| paths.iter().any(|path| word(path).is_some_and(|word| word == ANY)))
                };
                if any(graph.first(), |path| path.first()) {
                    return Err("automaton cannot lead with an ANY transition".into());
                }
                if any(graph.last(), |path| path.last()) {
                    return Err("automaton cannot end with an ANY transition".into());
                }
                // One term or another at every position is a phrase, with a hole for any term.
                let positions = |paths: &Vec<Vec<String>>| match paths.as_slice() {
                    [path] => Some(path.iter().map(|term| vec![term.clone()]).collect::<Vec<_>>()),
                    paths => paths.iter().all(|path| path.len() == 1).then(|| vec![paths.concat()]),
                };
                let query = match graph.iter().map(positions).collect::<Option<Vec<_>>>() {
                    Some(positions) => {
                        let positions: Vec<(u32, Vec<String>)> =
                            (0..).zip(positions.concat()).filter(|(_, terms)| !terms.iter().any(|term| term == ANY)).collect();
                        if positions.len() > 1 && options < IndexOptions::Positions && index.statistics(field).is_some() {
                            return Err(index.phrase_without_positions(field, &positions, 0));
                        }
                        Query::Phrase(field.clone(), positions, 0)
                    }
                    None => Query::Graph(field.clone(), graph),
                };
                Ok(query.labeled(Label::Automaton))
            }
            (None, Some(NonEmpty(name)), Some(_)) => {
                let expanded = synonym_boolean(index, field, name, text, occur)?;
                Ok(expanded.map_or(Query::NONE, |expanded| boost_exact_match(expanded, exact)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::analysis::Analyzer;
    use crate::engine::{SynonymMapping, Synonyms};
    use crate::model::{Detail, SynonymStatus};

    /// What a synonym query without `matchCriteria` finds. `fast` and `quick` are synonyms.
    fn found(index_options: &str, query: &str) -> Result<Vec<u32>, String> {
        let field = doc! {"type": "string", "analyzer": "lucene.whitespace", "indexOptions": index_options};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": {"f": field}}});
        let mapping = doc! {"mappingType": "equivalent", "synonyms": ["fast", "quick", "in a hurry"]};
        let mapping = SynonymMapping::new(Analyzer::stock("lucene.whitespace").unwrap(), &[mapping]).unwrap();
        let synonyms = Synonyms { status: Detail::new(SynonymStatus::Ready, None), mapping: Some(mapping) };
        engine.synonyms.insert("s".to_owned(), synonyms);
        for text in ["a quick red car", "a car in a hurry", "red cars"] {
            engine.upsert(&doc! {"_id": text, "f": text});
        }
        let options = Options {
            fuzzy: None,
            synonyms: Some(NonEmpty("s".to_owned())),
            score: None,
            path: OneOrMore(vec![Path::Field(FieldName::path("f"))]),
            query: OneOrMore(vec![NonEmpty(query.to_owned())]),
            match_criteria: None,
        };
        Ok(Valid(options).query(&engine)?.run(&engine).into_iter().map(|(doc, _)| doc).collect())
    }

    #[rstest::rstest]
    #[case::a_synonym("positions", "fast red", Ok(vec![0]))]
    #[case::a_synonym_of_several_words("positions", "car fast", Ok(vec![1]))]
    #[case::any_word_between("positions", "fast * car", Ok(vec![0]))]
    #[case::any_word_at_the_start("positions", "* car", Err("automaton cannot lead with an ANY transition"))]
    #[case::any_word_at_the_end("positions", "car *", Err("automaton cannot end with an ANY transition"))]
    #[case::only_one_word_can_match_without_positions("freqs", "fast", Ok(vec![0]))]
    #[case::a_phrase_needs_positions(
        "freqs",
        "red car",
        Err("field \"$type:string/f\" was indexed without position data; cannot run PhraseQuery (phrase=$type:string/f:\"red car\")")
    )]
    fn synonyms_without_match_criteria_are_read_as_a_phrase(
        #[case] index_options: &str,
        #[case] query: &str,
        #[case] expected: Result<Vec<u32>, &str>,
    ) {
        assert_eq!(found(index_options, query), expected.map_err(str::to_owned));
    }
}
