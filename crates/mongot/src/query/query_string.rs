//! The `queryString` operator: Lucene's classic query syntax, as `QueryStringParser` configures it.

use std::ops::{Bound, RangeBounds};

use serde::Deserialize;

use super::builder::{boolean_query, phrase};
use super::classic::{self, Leaf, Problem};
use super::options::{NonEmpty, Score};
use super::term::Pattern;
use super::{Operator, Paths, regexp};
use crate::analysis::Analyzer;
use crate::engine::{Engine, FieldName, IndexOptions, Label, MultiTerm, Occur, Query, fuzzy_query};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryString {
    score: Option<Score>,
    query: NonEmpty,
    default_path: String,
}

impl Operator for QueryString {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let query = classic::parse(&self.query.0, &self.default_path, &mut |path, leaf| clause(index, path, leaf))?;
        Score::apply(self.score.as_ref(), index, query.unwrap_or(Query::NONE))
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(Paths::new([self.default_path.clone()], self.score.as_ref()))
    }
}

/// The query of one clause (`QueryStringParser.get*Query`).
fn clause(index: &Engine, path: &str, leaf: Leaf) -> Result<Option<Query>, Problem> {
    if matches!((path, &leaf), ("*", Leaf::Wildcard(pattern)) if pattern == "*") {
        return Ok(Some(Query::MatchAll));
    }
    if path.starts_with('$') {
        return Err(format!("field {path} cannot begin with $").into());
    }
    let field = FieldName::path(path);
    let analyzer = super::search_field(index, &field)?.0;
    Ok(match leaf {
        Leaf::Text(text) => boolean_query(&field, &analyzer.analyze(&text), Occur::Should),
        Leaf::Phrase(text, slop) => match phrase(&field, &analyzer.analyze(&text), slop.unsigned_abs()) {
            Some(Query::Phrase(..)) if slop < 0 => return Err(Problem::Other(format!("Slop must be >= 0, got {slop}"))),
            // Only Lucene notices this, where the field has terms.
            Some(Query::Phrase(field, positions, slop)) if index.index_options(&field) < IndexOptions::Positions => {
                if index.statistics(&field).is_none() {
                    return Ok(Some(Query::NONE));
                }
                return Err(Problem::Other(index.phrase_without_positions(&field, &positions, slop)));
            }
            query => query,
        },
        Leaf::Fuzzy(_, edits) if edits < 0.0 => {
            return Err("Minimum similarity for a FuzzyQuery has to be between 0.0f and 1.0f !".into());
        }
        Leaf::Fuzzy(_, edits) if edits >= 1.0 && edits.fract() != 0.0 => return Err("Fractional edit distances are not allowed!".into()),
        Leaf::Fuzzy(text, edits) => {
            let term = analyzer.normalize(&text)?;
            let edits = max_edits(edits, term.chars().count());
            let label = Label::Pattern(MultiTerm::Fuzzy(edits, 0), field.clone(), term.clone());
            Some(fuzzy_query(index, &field, &term, edits, 0, 50).labeled(label))
        }
        Leaf::Prefix(text) if text.starts_with('*') => return Err("'*' not allowed as first character in PrefixQuery".into()),
        Leaf::Prefix(text) => Some(Pattern::Prefix.query(&field, &analyzer.normalize(&text)?)?),
        Leaf::Wildcard(pattern) if pattern.starts_with(['*', '?']) => {
            return Err("'*' or '?' not allowed as first character in WildcardQuery".into());
        }
        Leaf::Wildcard(pattern) => {
            Some(Pattern::Wildcard.query(&field, &normalized_wildcard(&analyzer, &pattern)?).map_err(Problem::Other)?)
        }
        Leaf::Regexp(pattern) => {
            let text = analyzer.normalize(&pattern)?;
            regexp::parse(&text).map_err(|_invalid| format!("'{pattern}' is not a valid regular expression"))?;
            Some(Pattern::Regex.query(&field, &text).map_err(Problem::Other)?)
        }
        Leaf::Range(low, high, includes_low, includes_high) => {
            let normalized = |bound: Option<String>| bound.map(|bound| analyzer.normalize(&bound)).transpose();
            let (low, high) = (normalized(low)?, normalized(high)?);
            let text = |bound: &Option<String>| bound.clone().unwrap_or_else(|| "*".to_owned());
            let (open, close) = (if includes_low { '[' } else { '{' }, if includes_high { ']' } else { '}' });
            let label = Label::Pattern(MultiTerm::Range, field.clone(), format!("{open}{} TO {}{close}", text(&low), text(&high)));
            let bound = |term: Option<String>, included| match term {
                None => Bound::Unbounded,
                Some(term) if included => Bound::Included(term),
                Some(term) => Bound::Excluded(term),
            };
            let bounds = (bound(low, includes_low), bound(high, includes_high));
            let terms = index.terms(&field, "").map(|(term, _)| term.to_owned()).filter(|term| bounds.contains(term));
            let terms = terms.map(|term| Query::term(&field, &term)).collect();
            Some(Query::compose(terms, Occur::Should).constant().labeled(label))
        }
    })
}

/// `FuzzyQuery.floatToEdits`: a number of edits, or below 1 the share of the term that must be the same.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::as_conversions,
    reason = "Lucene narrows to an int, and NaN to 0, and the result is at most 2"
)]
fn max_edits(similarity: f32, length: usize) -> u32 {
    match similarity {
        0.0 => 0,
        edits if edits >= 1.0 => edits.min(2.0) as u32,
        share => ((1.0 - f64::from(share)) * length as f64).min(2.0) as u32,
    }
}

/// `QueryParserBase.analyzeWildcard`: what lies between wildcards and escaped characters is normalized.
fn normalized_wildcard(analyzer: &Analyzer, pattern: &str) -> Result<String, String> {
    let (mut normalized, mut plain, mut characters) = (String::new(), String::new(), pattern.chars());
    while let Some(character) = characters.next() {
        let escaped = if character == '\\' { characters.next() } else { None };
        if escaped.is_none() && !matches!(character, '*' | '?') {
            plain.push(character);
            continue;
        }
        normalized += &analyzer.normalize(&std::mem::take(&mut plain))?;
        normalized.extend(std::iter::once(character).chain(escaped));
    }
    Ok(normalized + &if plain.is_empty() { plain } else { analyzer.normalize(&plain)? })
}
