//! Lucene's `QueryBuilder`: the query of an analyzed text on one field.

use heck::ToShoutySnakeCase;

use super::graph;
use crate::analysis::Token;
use crate::engine::{DocFreq, Engine, FieldName, IndexOptions, Occur, Query, Stretch};

/// `TextQueryFactory.SYNONYMS_DISMAX_TIEBREAKER_VALUE`.
const SYNONYMS_DISMAX_TIE_BREAKER: f32 = 0.1;

/// `createBooleanQuery`: any (`Should`) or all (`Must`) of the terms; terms stacked on one
/// position count as one. `None` when the text has no terms.
pub fn boolean_query(field: &FieldName, tokens: &[Token], occur: Occur) -> Option<Query> {
    if graph::is_graph(tokens) {
        return Some(graph::boolean(field, tokens, occur));
    }
    let positions = positions(tokens).into_iter();
    let clauses = positions.map(|(_, terms)| Query::Terms(field.clone(), terms, DocFreq(None)));
    (!tokens.is_empty()).then(|| Query::compose(clauses.collect(), occur))
}

/// `createPhraseQuery`: the terms at their positions, within `slop` moves. A phrase needs a
/// field that keeps positions; `user` names who asks, for the error.
pub fn phrase_query(index: &Engine, field: &FieldName, tokens: &[Token], slop: u32, user: &str) -> Result<Option<Query>, String> {
    if positions(tokens).len() > 1 && super::search_field(index, field)?.1 < IndexOptions::Positions {
        return Err(format!(
            "field {field} not indexed as string with indexOptions=offset or \
             indexOptions=positions, which is required for {user}"
        ));
    }
    Ok(phrase(field, tokens, slop))
}

/// `phrase_query` on a field that may keep no positions.
pub fn phrase(field: &FieldName, tokens: &[Token], slop: u32) -> Option<Query> {
    if graph::is_graph(tokens) {
        return Some(graph::phrase(field, tokens, slop));
    }
    let mut positions = positions(tokens);
    match positions.pop() {
        Some((_, terms)) if positions.is_empty() => Some(Query::Terms(field.clone(), terms, DocFreq(None))),
        Some(last) => {
            positions.push(last);
            Some(Query::Phrase(field.clone(), positions, slop))
        }
        None => None,
    }
}

/// The terms of each position, with the position counted from the start of the text.
pub fn positions(tokens: &[Token]) -> Vec<(u32, Vec<String>)> {
    let mut positions: Vec<(u32, Vec<String>)> = Vec::new();
    for token in tokens {
        match positions.last_mut() {
            Some((_, terms)) if token.position_increment == 0 => terms.push(token.term.clone()),
            last => {
                let position = last.map_or(0, |(position, _)| *position) + token.position_increment;
                positions.push((position, vec![token.term.clone()]));
            }
        }
    }
    positions
}

/// `createBooleanQuery` of a synonym analyzer. Synonyms of one word count as one term with it.
/// With synonyms of several words each reading of a stretch is a term or a phrase, and the best
/// one counts (`analyzeGraphBoolean`, then `rewriteBooleanQueryToDismaxForSynonymTerm`).
pub fn synonym_boolean(index: &Engine, field: &FieldName, name: &str, text: &str, occur: Occur) -> Result<Option<Query>, String> {
    let graph = synonym_graph(index, field, name, text)?;
    if let Some(tokens) = flat(&graph) {
        return Ok(boolean_query(field, &tokens, occur));
    }
    if super::search_field(index, field)?.1 < IndexOptions::Positions {
        return Err(format!(
            "field {field} not indexed as string with indexOptions=offset or indexOptions=positions, \
             which is required for text operator queries using synonyms"
        ));
    }
    let reading = |path: &Vec<String>| match path.as_slice() {
        [term] => Query::term(field, term),
        terms => Query::Phrase(field.clone(), (0..).zip(terms.iter().map(|term| vec![term.clone()])).collect(), 0),
    };
    let reading_of = |stretch: &Stretch| match stretch.paths.iter().all(|path| path.len() == 1) {
        true => Query::Terms(field.clone(), stretch.paths.concat(), DocFreq(None)),
        false => Query::DisMax(stretch.paths.iter().map(reading).collect(), SYNONYMS_DISMAX_TIE_BREAKER),
    };
    Ok(Some(Query::Boolean(graph.iter().map(|stretch| (occur, reading_of(stretch))).collect())))
}

/// `createPhraseQuery` of a synonym analyzer. With synonyms of several words it is any of the
/// phrases the query can be read as (`analyzeGraphPhrase`).
pub fn synonym_phrase(index: &Engine, field: &FieldName, name: &str, text: &str, slop: u32, user: &str) -> Result<Option<Query>, String> {
    let graph = synonym_graph(index, field, name, text)?;
    match flat(&graph) {
        Some(tokens) => phrase_query(index, field, &tokens, slop, user),
        None => {
            let phrases = readings(&graph).into_iter().map(|tokens| phrase_query(index, field, &tokens, slop, user));
            let phrases: Vec<Query> = phrases.collect::<Result<Vec<_>, _>>()?.into_iter().flatten().collect();
            Ok(Some(Query::Boolean(phrases.into_iter().map(|phrase| (Occur::Should, phrase)).collect())))
        }
    }
}

/// The query of `text` on `field` as the synonym mapping `name` expands it.
pub fn synonym_graph(index: &Engine, field: &FieldName, name: &str, text: &str) -> Result<Vec<Stretch>, String> {
    let synonyms = index.synonyms.get(name);
    let synonyms = synonyms.ok_or_else(|| format!("unknown synonym mapping name \"{name}\""))?;
    let state = format!("{:?}", synonyms.status.status_code).to_shouty_snake_case();
    let not_ready = || format!("synonym mapping \"{name}\" is in state {state} and is not ready to service queries");
    let mapping = synonyms.mapping.as_ref().ok_or_else(not_ready)?;
    let (analyzer, _) = super::search_field(index, field)?;
    if mapping.analyzer != analyzer {
        return Err(format!(
            "synonym mapping \"{name}\" is only allowed with {} analyzer, field {field} is \
             analyzed with {} analyzer",
            mapping.analyzer.name(),
            analyzer.name()
        ));
    }
    Ok(mapping.analyze(text))
}

/// The graph as a token stream with synonyms stacked on their word, when every synonym in it
/// is one word.
fn flat(graph: &[Stretch]) -> Option<Vec<Token>> {
    let stacked = |stretch: &Stretch| {
        let increments = std::iter::once(stretch.position_increment).chain(std::iter::repeat(0));
        let token = |(path, position_increment): (&Vec<String>, u32)| match path.as_slice() {
            [term] => Some(Token { term: term.clone(), position_increment, ..Token::default() }),
            _ => None,
        };
        stretch.paths.iter().zip(increments).map(token).collect::<Option<Vec<Token>>>()
    };
    Some(graph.iter().map(stacked).collect::<Option<Vec<_>>>()?.concat())
}

/// Every way to read the graph from start to end (`GraphTokenStreamFiniteStrings`).
fn readings(graph: &[Stretch]) -> Vec<Vec<Token>> {
    let mut readings = vec![Vec::new()];
    for stretch in graph {
        let increments = |path: &[String]| std::iter::once(stretch.position_increment).chain(std::iter::repeat_n(1, path.len()));
        let tokens = |path: &Vec<String>| {
            let tokens = path.iter().zip(increments(path));
            tokens
                .map(|(term, position_increment)| Token { term: term.clone(), position_increment, ..Token::default() })
                .collect::<Vec<_>>()
        };
        let longer = |reading: &Vec<Token>| stretch.paths.iter().map(|path| [reading.clone(), tokens(path)].concat()).collect::<Vec<_>>();
        readings = readings.iter().flat_map(longer).collect();
    }
    readings
}

/// `SynonymQueryUtil.boostExactMatchSynonymQuery`: a query that accepts synonyms also scores
/// the query without them, counted double. A plain term or phrase query has no synonyms in it.
pub fn boost_exact_match(expanded: Query, exact: Query) -> Query {
    let plain = match &expanded {
        Query::Terms(_, terms, _) => terms.len() == 1,
        Query::Phrase(_, positions, _) => positions.iter().all(|(_, terms)| terms.len() == 1),
        _ => false,
    };
    if plain { expanded } else { Query::compose(vec![expanded, exact.boosted(2.0)], Occur::Should) }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn tokens(tokens: &[(&str, u32)]) -> Vec<Token> {
        let token = |(term, position_increment): &(&str, u32)| Token {
            term: (*term).to_owned(),
            position_increment: *position_increment,
            ..Token::default()
        };
        tokens.iter().map(token).collect()
    }

    fn field() -> FieldName {
        FieldName::path("f")
    }

    fn phrase(tokens: &[Token], options: &str) -> Result<Option<Query>, String> {
        let fields = doc! {"f": {"type": "string", "indexOptions": options}};
        let index = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        phrase_query(&index, &field(), tokens, 2, "phrases")
    }

    #[test]
    fn stacked_terms_are_one_clause() {
        let tokens = tokens(&[("red", 1), ("car", 1), ("automobile", 0)]);
        let synonyms = Query::Terms(field(), vec!["car".into(), "automobile".into()], DocFreq(None));
        let expected = Query::compose(vec![Query::term(&field(), "red"), synonyms], Occur::Must);
        assert_eq!(boolean_query(&field(), &tokens, Occur::Must), Some(expected));
    }

    #[test]
    fn a_phrase_keeps_the_gap_of_a_removed_word() {
        let tokens = tokens(&[("knight", 1), ("day", 3)]);
        let positions = vec![(1, vec!["knight".into()]), (4, vec!["day".into()])];
        assert_eq!(phrase(&tokens, "positions"), Ok(Some(Query::Phrase(field(), positions, 2))));
    }

    #[test]
    fn a_phrase_of_several_terms_needs_positions() {
        let two = tokens(&[("cannot", 1), ("refuse", 1)]);
        assert!(phrase(&two, "docs").is_err());
        let one = tokens(&[("refuse", 1)]);
        assert_eq!(phrase(&one, "docs"), Ok(Some(Query::term(&field(), "refuse"))));
        assert_eq!(phrase(&[], "docs"), Ok(None));
    }
}
