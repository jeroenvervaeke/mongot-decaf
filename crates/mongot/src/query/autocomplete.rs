//! The `autocomplete` operator: grams of an `autocomplete` field (`AutocompleteQueryFactory`).

use serde::Deserialize;

use super::builder::{boolean_query, phrase_query};
use super::options::{Fuzzy, NonEmpty, Score};
use super::{Operator, Paths};
use crate::bsonx::OneOrMore;
use crate::engine::{Engine, FieldName, IndexOptions, Label, MultiTerm, Occur, Query, automaton_query, max_clauses};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Autocomplete {
    score: Option<Score>,
    path: String,
    query: OneOrMore<NonEmpty>,
    fuzzy: Option<Fuzzy>,
    #[serde(default)]
    token_order: TokenOrder,
}

/// Whether the words of a query string may match apart from each other.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum TokenOrder {
    #[default]
    Any,
    Sequential,
}

impl Operator for Autocomplete {
    /// A gram of the field has to match; a match on the same path indexed as a string adds to
    /// the score.
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let path = &self.path;
        let mapping = index
            .autocomplete(path)
            .filter(|_| super::is_in_scope(index, path))
            .ok_or_else(|| format!("autocomplete index field definition not present at path {path}"))?;
        let prefix_length = self.fuzzy.as_ref().map_or(0, |fuzzy| fuzzy.prefix_length.unwrap_or(0));
        if usize::try_from(prefix_length).is_ok_and(|length| mapping.max_grams < length) {
            return Err("minimum fuzzy prefix length must be less than the maximum indexed token length".to_owned());
        }
        let texts = self.query.0.iter().map(|NonEmpty(text)| text.as_str());
        let words: Vec<String> = match self.token_order {
            TokenOrder::Any => texts.clone().flat_map(|text| mapping.words(text)).collect(),
            TokenOrder::Sequential => Vec::new(),
        };
        let mut tokens: Vec<String> = Vec::new();
        for token in words.iter().map(String::as_str).chain(texts.clone()).map(|text| mapping.normalize(text)) {
            let Some(token) = token? else { continue };
            if !tokens.contains(&token) {
                tokens.push(token);
                if tokens.len() > max_clauses() {
                    return Err(Query::too_many_clauses(max_clauses()));
                }
            }
        }
        if tokens.is_empty() {
            return Err("no search tokens produced for autocomplete query after analysis; query tokens may have been removed by token \
                        filters such as stop word filters"
                .to_owned());
        }
        let field = FieldName::autocomplete(path);
        let gram = |token: &String| match &self.fuzzy {
            // A token within the exact prefix has nothing left to be fuzzy about.
            Some(fuzzy) if u32::try_from(token.encode_utf16().count()).is_ok_and(|length| length > prefix_length) => {
                let edits = fuzzy.max_edits.as_ref().map_or(2, |edits| edits.0.unsigned_abs());
                let label = Label::Pattern(MultiTerm::Automaton(edits, prefix_length), field.clone(), token.clone());
                automaton_query(index, &field, token, edits, prefix_length).labeled(label)
            }
            _ => Query::term(&field, token),
        };
        let string = FieldName::path(path);
        let (analyzer, options) = super::search_field(index, &string)?;
        let mut exact = Vec::new();
        for text in texts {
            let tokens = analyzer.analyze(text);
            exact.extend(match self.token_order {
                TokenOrder::Sequential if options >= IndexOptions::Positions => phrase_query(index, &string, &tokens, 0, "autocomplete")?,
                _ => boolean_query(&string, &tokens, Occur::Should),
            });
        }
        let grams = Query::compose(tokens.iter().map(gram).collect(), Occur::Should);
        let query = Query::Boolean(vec![(Occur::Must, grams), (Occur::Should, Query::compose(exact, Occur::Should))]);
        Score::apply(self.score.as_ref(), index, query)
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(Paths::new([self.path.clone()], self.score.as_ref()))
    }
}
