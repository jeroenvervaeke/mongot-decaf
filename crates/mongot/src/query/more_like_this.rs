//! The `moreLikeThis` operator: documents that share terms with the given documents
//! (`MoreLikeThisQueryFactory` over Lucene's `MoreLikeThis`).

use std::collections::BTreeMap;

use bson::Document;
use indexmap::IndexMap;
use serde::Deserialize;

use super::options::Score;
use super::{Operator, Paths};
use crate::bsonx::OneOrMore;
use crate::engine::{Engine, FieldName, Occur, Query, Queue, leaves};
use crate::java;

/// The most tokens of a text that count.
const MAX_TOKENS: usize = 5000;
/// The most terms to search for.
const MAX_TERMS: usize = 25;
/// A term must be in at least this many documents to be searched for.
const MIN_DOC_FREQ: usize = 2;

#[derive(Debug, Deserialize)]
pub struct MoreLikeThis {
    like: OneOrMore<Like>,
    score: Option<Score>,
}

/// A document to find others like, with its values as the user wrote them (`bsonx::document`).
#[derive(Debug, Deserialize)]
struct Like(#[serde(deserialize_with = "crate::bsonx::document")] Document);

impl Operator for MoreLikeThis {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let mut fields: BTreeMap<String, Terms> = BTreeMap::new();
        for (path, value) in self.like.0.iter().flat_map(|Like(like)| leaves(like)) {
            let Some(text) = value.as_str().filter(|_| index.embedded_root(&path).is_none()) else { continue };
            for field in index.fields().filter(|field| *field.path == *path && **field != FieldName::autocomplete(&path)) {
                let terms =
                    fields.entry(index.lucene_field(field)).or_insert_with(|| Terms { field: field.clone(), counts: IndexMap::new() });
                for token in super::search_field(index, field)?.0.analyze(text).into_iter().take(MAX_TOKENS) {
                    *terms.counts.entry(token.term).or_default() += 1.0;
                }
            }
        }
        let terms = best(index, fields).into_iter().map(|(field, term)| (Occur::Should, Query::term(&field, &term)));
        Score::apply(self.score.as_ref(), index, Query::Boolean(terms.collect()))
    }

    fn paths(&self) -> Result<Paths, String> {
        Err("Operator: moreLikeThis not allowed in embeddedDocs".into())
    }
}

/// The terms of a field in the given documents.
struct Terms {
    field: FieldName,
    /// How often each term occurs, in the order they were found.
    counts: IndexMap<String, f32>,
}

/// The terms with the highest tf·idf (`MoreLikeThis.createQueue`), in the order Lucene gives them. Among
/// equal ones that depends on the order of Java's hash maps.
fn best(index: &Engine, fields: BTreeMap<String, Terms>) -> Vec<(FieldName, String)> {
    let size = fields.len();
    let mut fields: Vec<(String, Terms)> = fields.into_iter().collect();
    fields.sort_by_key(|(name, _)| java::hash_slot(name, size));
    let limit = fields.iter().map(|(_, terms)| terms.counts.len()).sum::<usize>().min(MAX_TERMS);
    let mut queue = Queue::new();
    let less = |a: &(f32, _, _), b: &(f32, _, _)| a.0 < b.0;
    for (_, Terms { field, counts }) in fields {
        let documents = index.statistics(&field).map_or(0, |statistics| statistics.doc_count);
        let size = counts.len();
        let mut counts: Vec<_> = counts.into_iter().collect();
        counts.sort_by_key(|(term, _)| java::hash_slot(term, size));
        for (term, count) in counts {
            let Some(&(_, doc_freq)) = index.known(&field, [term.as_str()]).first().filter(|(_, doc_freq)| *doc_freq >= MIN_DOC_FREQ)
            else {
                continue;
            };
            let score = count * idf(doc_freq, documents);
            if queue.len() < limit {
                queue.push((score, field.clone(), term), less);
            } else if queue.top().is_some_and(|(least, ..)| *least < score) {
                queue.replace_top((score, field.clone(), term), less);
            }
        }
    }
    std::iter::from_fn(|| queue.pop(less)).map(|(_, field, term)| (field, term)).collect()
}

/// `ClassicSimilarity.idf`.
#[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::as_conversions, reason = "as in Lucene")]
fn idf(doc_freq: usize, documents: u64) -> f32 {
    (((documents + 1) as f64 / (doc_freq + 1) as f64).ln() + 1.0) as f32
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    #[test]
    fn the_best_terms_are_searched_for() {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let words: Vec<String> = ('a'..='z').chain('0'..='9').map(String::from).collect();
        for id in 0..2 {
            engine.upsert(&doc! {"_id": id, "f": words.join(" ")});
        }
        engine.upsert(&doc! {"_id": 2, "f": "a b once"});
        // All but `a`, `b` and the last two are equally rare, and only one document has `once`.
        let like = doc! {"f": format!("once {} a 8 9", words.join(" "))};
        let operator = MoreLikeThis { like: OneOrMore(vec![Like(like)]), score: None };
        let query = operator.query(&engine).unwrap();
        let terms: Vec<&str> = query
            .clauses()
            .unwrap()
            .1
            .iter()
            .filter_map(|(_, term)| match term {
                Query::Terms(_, terms, _) => terms.first().map(String::as_str),
                _ => None,
            })
            .collect();
        assert_eq!((terms.len(), terms.contains(&"b"), terms.contains(&"once")), (25, false, false));
        assert!(["a", "8", "9"].iter().all(|term| terms.contains(term)), "{terms:?}");
    }
}
