//! Whether a segment has a scorer for a query, as Lucene's weights decide it. The collectors of
//! an explain have work in a segment once it has one.

use std::ops::Bound;

use super::plan::plan;
use super::segment::Part;
use super::typed::term_type;
use super::{Engine, Occur, Predicate, Query, Span, Value};

/// Whether a query computes scores, which decides how Lucene looks up its terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scores {
    Unneeded,
    Needed,
}

/// How the collectors take the matches, which decides how Lucene scores a conjunction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collection {
    /// The best ones (`TOP_SCORES`, `TOP_DOCS`).
    Best,
    /// Every one (`COMPLETE`), to count or to facet all of them.
    Every,
}

/// Whether Lucene may score a query in bulk, or a `DisableBulkScorerQuery` around it keeps it to
/// its default bulk scorer, which hands the collectors a scorer before it looks for matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bulk {
    Allowed,
    Disabled,
}

impl Collection {
    /// How the collectors take the matches of a query that may or may not be scored in bulk:
    /// without bulk scoring, every match is taken as the best ones are.
    pub fn scored(self, bulk: Bulk) -> Self {
        if bulk == Bulk::Disabled { Self::Best } else { self }
    }
}

impl Query {
    /// Whether a segment has a scorer for the query, as Lucene's weights decide it: a term that
    /// only deleted documents have gives one, and so do required clauses that each have one,
    /// whether or not a document matches them all. To collect every match, Lucene scores a
    /// conjunction in bulk, which has no scorer where a required clause has a cost of 0.
    pub fn has_scorer(&self, engine: &Engine, scores: Scores, collection: Collection) -> bool {
        let query = self.clone().rewrite();
        let required = match collection {
            Collection::Best => Vec::new(),
            Collection::Every => conjunction(engine, &query),
        };
        let costs: Vec<Vec<bool>> = required.iter().map(|query| costs(engine, query)).collect();
        let bulk = |part: usize| required.len() < 2 || costs.iter().all(|cost| cost.get(part) == Some(&true));
        scorers(engine, &query, scores).into_iter().enumerate().any(|(part, scorer)| scorer && bulk(part))
    }
}

/// Whether each segment has a scorer for the query.
fn scorers(engine: &Engine, query: &Query, scores: Scores) -> Vec<bool> {
    let all = |lists: Vec<Vec<bool>>, wanted: usize| at_least(engine, &lists, wanted);
    let per_part = |has: &dyn Fn(&Part) -> bool| engine.parts.iter().map(has).collect();
    match query {
        Query::Boolean(clauses) | Query::AtLeast(_, clauses) => {
            let minimum = if let Query::AtLeast(minimum, _) = query { usize::try_from(*minimum).unwrap_or(usize::MAX) } else { 0 };
            let of = |wanted: &[(Occur, Scores)]| {
                let scored = |occur: &Occur| wanted.iter().find(|(own, _)| own == occur).map(|(_, own)| scores.min(*own));
                let scorers = |(occur, query): &(Occur, Query)| Some(scorers(engine, query, scored(occur)?));
                clauses.iter().filter_map(scorers).collect::<Vec<_>>()
            };
            let required = of(&[(Occur::Must, Scores::Needed), (Occur::Filter, Scores::Unneeded)]);
            let wanted = required.len();
            if required.is_empty() { all(of(&[(Occur::Should, Scores::Needed)]), minimum.max(1)) } else { all(required, wanted) }
        }
        Query::Phrase(field, positions, _) => {
            let any = |terms: &Vec<String>| {
                let terms = terms.iter().map(|term| Query::term(field, term)).collect();
                scorers(engine, &Query::compose(terms, Occur::Should), Scores::Needed)
            };
            all(positions.iter().map(|(_, terms)| any(terms)).collect(), positions.len())
        }
        // A lookup that needs no statistics is lazy: the terms index only rules out a term outside
        // the range of the terms of the segment (`SegmentTermsEnum.prepareSeekExact`).
        Query::Terms(field, terms, _) if scores == Scores::Unneeded => {
            per_part(&|part| part.segment.fields.get(field).is_some_and(|field| terms.iter().any(|term| field.spans(term))))
        }
        Query::Exists(path) => per_part(&|part| spans(field_names(part), path)),
        Query::Matching(field, _) => per_part(&|part| part.segment.fields.get(field).is_some_and(|field| field.len() > 0)),
        // An exact search has a scorer wherever its filter has one.
        Query::Nearest(_, _, knn) if knn.approximate.is_none() && knn.filter.is_some() => {
            knn.filter.as_deref().map_or_else(Vec::new, |filter| scorers(engine, filter, Scores::Unneeded))
        }
        Query::Constant(query) => scorers(engine, query, Scores::Unneeded),
        Query::Function(query, expression) => scorers(engine, query, if expression.uses_score() { scores } else { Scores::Unneeded }),
        Query::Boost(query, _) | Query::Labeled(_, query) | Query::Embedded(_, query, _) => scorers(engine, query, scores),
        Query::Span(span) => spans_of(engine, span),
        Query::Typed(path, predicate) => term_lookups(engine, path, predicate).unwrap_or_else(|| matched(engine, query)),
        leaf => matched(engine, leaf),
    }
}

/// Whether each segment has spans for a span query: every term of it that is needed is in the
/// segment, whether or not the spans meet (`SpanWeight.getSpans`).
fn spans_of(engine: &Engine, span: &Span) -> Vec<bool> {
    let all =
        |spans: &[&Span], wanted: usize| at_least(engine, &spans.iter().map(|span| spans_of(engine, span)).collect::<Vec<_>>(), wanted);
    match span {
        Span::Term(field, term) => {
            engine.parts.iter().map(|part| part.segment.fields.get(field).is_some_and(|field| field.find(term).is_some())).collect()
        }
        Span::Or(spans) => all(&spans.iter().collect::<Vec<_>>(), 1),
        Span::Ordered(spans, _) | Span::Unordered(spans, _) => all(&spans.iter().collect::<Vec<_>>(), spans.len()),
        Span::First(span, _) | Span::Not(span, _) => spans_of(engine, span),
        Span::Containing(big, little) | Span::Within(big, little) => all(&[big, little], 2),
    }
}

/// Whether each segment has a scorer for a predicate on terms, which needs no document: a range
/// or a set of terms needs the field, and a single term has to lie within its terms
/// (`SegmentTermsEnum.prepareSeekExact`). `None` for a predicate on points.
fn term_lookups(engine: &Engine, path: &str, predicate: &Predicate) -> Option<Vec<bool>> {
    let bounded = |bound: &Bound<Value>| match bound {
        Bound::Included(value) | Bound::Excluded(value) => Some(value.clone()),
        Bound::Unbounded => None,
    };
    let values: Vec<Value> = match predicate {
        Predicate::Range(lower, upper) => [lower, upper].into_iter().filter_map(bounded).collect(),
        Predicate::In(values) => values.clone(),
        _ => return None,
    };
    let kind = values.first().and_then(term_type)?;
    if values.iter().any(|value| term_type(value) != Some(kind)) {
        return None;
    }
    let single = matches!((predicate, values.as_slice()), (Predicate::In(_), [_]));
    let lookup = |part: &Part| {
        let terms = part.segment.typed.distinct(path).find(|terms| terms.first().and_then(term_type) == Some(kind));
        terms.is_some_and(|terms| !single || values.iter().all(|value| between(terms, value)))
    };
    Some(engine.parts.iter().map(lookup).collect())
}

/// Whether `value` lies between the least and the greatest of `terms`.
fn between(terms: &[Value], value: &Value) -> bool {
    let side = |wanted: fn(std::cmp::Ordering) -> bool| terms.iter().any(|term| term.compare(value).is_some_and(wanted));
    side(std::cmp::Ordering::is_le) && side(std::cmp::Ordering::is_ge)
}

/// Whether each segment has a document, live or deleted, that matches the query.
fn matched(engine: &Engine, query: &Query) -> Vec<bool> {
    engine.parts.iter().zip(plan(engine, query, 1.0)).map(|(part, node)| !node.all(part.segment.len()).is_empty()).collect()
}

/// Each segment's guess whether the query matches more than no documents (`ScorerSupplier.cost`),
/// which looks the terms up: the least of the required clauses, else the sum of the others.
fn costs(engine: &Engine, query: &Query) -> Vec<bool> {
    let per_part = |has: &dyn Fn(&Part) -> bool| engine.parts.iter().map(has).collect();
    match query {
        Query::Boolean(clauses) | Query::AtLeast(_, clauses) => {
            let of = |wanted: &[Occur]| -> Vec<Vec<bool>> {
                clauses.iter().filter(|(occur, _)| wanted.contains(occur)).map(|(_, query)| costs(engine, query)).collect()
            };
            let required = of(&[Occur::Must, Occur::Filter]);
            let wanted = required.len();
            if required.is_empty() { at_least(engine, &of(&[Occur::Should]), 1) } else { at_least(engine, &required, wanted) }
        }
        Query::Constant(query) | Query::Boost(query, _) | Query::Function(query, _) | Query::Labeled(_, query) => costs(engine, query),
        Query::Terms(field, terms, _) => {
            per_part(&|part| part.segment.fields.get(field).is_some_and(|field| terms.iter().any(|term| field.find(term).is_some())))
        }
        Query::Exists(path) => per_part(&|part| field_names(part).any(|name| name == &**path)),
        other => scorers(engine, other, Scores::Needed),
    }
}

/// Whether each segment is in at least `wanted` of the lists.
fn at_least(engine: &Engine, lists: &[Vec<bool>], wanted: usize) -> Vec<bool> {
    (0..engine.parts.len()).map(|part| lists.iter().filter(|list| list.get(part) == Some(&true)).count() >= wanted).collect()
}

/// The required clauses of a query that Lucene scores as a conjunction, past the wrappers that
/// its rewrite removes: none when some `should` clause is optional.
fn conjunction<'q>(engine: &Engine, query: &'q Query) -> Vec<&'q Query> {
    match query {
        Query::Constant(query) | Query::Boost(query, _) => conjunction(engine, query),
        Query::Exists(_) if engine.has_embedded() => vec![&ROOT_DOCUMENTS, query],
        Query::Boolean(clauses) | Query::AtLeast(_, clauses) => {
            let minimum = if let Query::AtLeast(minimum, _) = query { usize::try_from(*minimum).unwrap_or(usize::MAX) } else { 0 };
            let optional = clauses.iter().filter(|(occur, _)| *occur == Occur::Should).count();
            let all_should = minimum >= optional;
            let required = |occur: &Occur| matches!(occur, Occur::Must | Occur::Filter) || (all_should && *occur == Occur::Should);
            let queries: Vec<&Query> = clauses.iter().filter(|(occur, _)| required(occur)).map(|(_, query)| query).collect();
            match (queries.as_slice(), clauses.len()) {
                ([only], 1) => conjunction(engine, only),
                _ if all_should => queries,
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// The filter on root documents that the reference adds to `exists` in an index with embedded
/// documents (`EmbeddedDocumentQueryFactory.parentFilter`). Every segment has root documents.
static ROOT_DOCUMENTS: Query = Query::MatchAll;

/// The paths in `$meta/fieldNames`: `_id` and the columns of facets are not among them.
fn field_names(part: &Part) -> impl Iterator<Item = &str> {
    part.segment.typed.paths().filter(|path| *path != "_id" && !path.starts_with('$'))
}

/// Whether `term` lies between the least and the greatest of `names`.
fn spans<'a>(names: impl Iterator<Item = &'a str>, term: &str) -> bool {
    let (mut below, mut above) = (false, false);
    for name in names {
        below |= name <= term;
        above |= name >= term;
    }
    below && above
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::engine::FieldName;

    #[rstest::rstest]
    #[case::a_term_of_a_live_document(&["a"], true)]
    #[case::a_term_of_a_deleted_document_only(&["d"], true)]
    #[case::terms_that_no_document_has_together(&["a", "c"], true)]
    #[case::a_term_of_no_document(&["a", "x"], false)]
    fn a_segment_has_a_scorer_when_each_required_term_is_in_it(#[case] terms: &[&str], #[case] expected: bool) {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let documents = [(1, "a b"), (2, "c"), (3, "d")].map(|(id, title)| doc! {"_id": id, "title": title});
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        engine.delete(&bson::Bson::Int32(3));
        let required = terms.iter().map(|term| (Occur::Must, Query::term(&FieldName::path("title"), term))).collect();
        assert_eq!(Query::Boolean(required).has_scorer(&engine, Scores::Needed, Collection::Best), expected);
    }

    #[rstest::rstest]
    #[case::a_term_within_the_terms_of_the_segment(Query::term(&FieldName::path("title"), "c").constant(), true)]
    #[case::a_term_after_them(Query::term(&FieldName::path("title"), "e").constant(), false)]
    #[case::a_scored_term_within_them(Query::term(&FieldName::path("title"), "c"), false)]
    #[case::a_path_within_the_paths_of_the_segment(Query::Exists("c".into()), true)]
    #[case::a_path_after_them(Query::Exists("zz".into()), false)]
    #[case::a_path_before_them_but_after_the_id(Query::Exists("a".into()), false)]
    fn a_lookup_without_scores_has_a_scorer_unless_the_terms_index_rules_it_out(#[case] query: Query, #[case] expected: bool) {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let documents = [doc! {"_id": 1, "title": "b", "b": 1}, doc! {"_id": 2, "title": "d", "d": 1}];
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        assert_eq!(query.has_scorer(&engine, Scores::Needed, Collection::Best), expected);
    }

    #[rstest::rstest]
    #[case::a_range_beyond_the_terms(Predicate::Range(Bound::Excluded(Value::Token("c".into())), Bound::Unbounded), true)]
    #[case::a_range_of_another_type(Predicate::Range(Bound::Excluded(Value::Boolean(true)), Bound::Unbounded), false)]
    #[case::a_set_of_terms_beyond_them(Predicate::In(vec![Value::Token("x".into()), Value::Token("y".into())]), true)]
    #[case::a_term_between_them(Predicate::In(vec![Value::Token("bb".into())]), true)]
    #[case::a_term_beyond_them(Predicate::In(vec![Value::Token("x".into())]), false)]
    fn a_predicate_on_terms_has_a_scorer_where_the_lookup_of_its_terms_allows_one(#[case] predicate: Predicate, #[case] expected: bool) {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": false, "fields": {"t": {"type": "token"}}}});
        let documents = [doc! {"_id": 1, "t": "b"}, doc! {"_id": 2, "t": "c"}];
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        assert_eq!(Query::Typed("t".into(), predicate).has_scorer(&engine, Scores::Unneeded, Collection::Best), expected);
    }

    #[rstest::rstest]
    #[case::near_terms_that_never_meet(Span::Unordered(vec![term("b"), term("d")], 0), true)]
    #[case::near_a_term_of_no_document(Span::Unordered(vec![term("b"), term("c")], 0), false)]
    #[case::either_term(Span::Or(vec![term("c"), term("d")]), true)]
    #[case::without_a_term_of_no_document(Span::Not(Box::new(term("b")), Box::new(term("c"))), true)]
    #[case::containing_a_term_of_no_document(Span::Containing(Box::new(term("b")), Box::new(term("c"))), false)]
    fn a_span_query_has_a_scorer_where_each_term_it_needs_is(#[case] span: Span, #[case] expected: bool) {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let documents = [doc! {"_id": 1, "title": "b"}, doc! {"_id": 2, "title": "d"}];
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        assert_eq!(Query::Span(span).has_scorer(&engine, Scores::Needed, Collection::Best), expected);
    }

    fn term(term: &str) -> Span {
        Span::Term(FieldName::path("title"), term.to_owned())
    }

    #[rstest::rstest]
    #[case::the_best_of_a_conjunction(Collection::Best, &["b", "c"], true)]
    #[case::every_match_of_a_conjunction_with_a_term_of_no_document(Collection::Every, &["b", "c"], false)]
    #[case::every_match_of_a_conjunction_of_terms_of_documents(Collection::Every, &["b", "d"], true)]
    #[case::every_match_of_one_term_of_no_document(Collection::Every, &["c"], true)]
    fn every_match_of_a_conjunction_needs_documents_for_each_required_term(
        #[case] collection: Collection,
        #[case] terms: &[&str],
        #[case] expected: bool,
    ) {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let documents = [doc! {"_id": 1, "title": "b"}, doc! {"_id": 2, "title": "d"}];
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        let required = terms.iter().map(|term| (Occur::Filter, Query::term(&FieldName::path("title"), term))).collect();
        assert_eq!(Query::Boolean(required).constant().has_scorer(&engine, Scores::Unneeded, collection), expected);
    }

    /// Next to embedded documents, `exists` is a conjunction with the filter on root documents.
    #[rstest::rstest]
    #[case::every_match_of_a_path_of_no_document(Collection::Every, "c", false)]
    #[case::the_best_matches_of_a_path_of_no_document(Collection::Best, "c", true)]
    #[case::every_match_of_a_path_of_embedded_documents(Collection::Every, "e.n", true)]
    #[case::every_match_kept_from_bulk_scoring(Collection::Every.scored(Bulk::Disabled), "c", true)]
    #[case::every_match_scored_in_bulk(Collection::Every.scored(Bulk::Allowed), "c", false)]
    fn every_match_of_exists_next_to_embedded_documents_needs_a_document_with_the_path(
        #[case] collection: Collection,
        #[case] path: &str,
        #[case] expected: bool,
    ) {
        let mut engine =
            Engine::new("default", &doc! {"mappings": {"dynamic": true, "fields": {"e": {"type": "embeddedDocuments", "dynamic": true}}}});
        let documents = [doc! {"_id": 1, "b": true, "e": [{"n": 1}]}, doc! {"_id": 2, "d": 1}];
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        assert_eq!(Query::Exists(path.to_owned()).has_scorer(&engine, Scores::Unneeded, collection), expected);
    }
}
