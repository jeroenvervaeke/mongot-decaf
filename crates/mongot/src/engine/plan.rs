//! Plans a query: looks up its terms and statistics, and makes one [`Node`] per segment.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use super::bm25::Scorer;
use super::cache;
use super::field::{Field, Term};
use super::graph::{ANY, graph_matches};
use super::load;
use super::node::{Boolean, Node, Sums};
use super::phrase::Phrase;
use super::query::scored_as;
use super::segment::Part;
use super::typed::{Checked, Selected};
use super::window::{FULL, WINDOW, at, bit_set, count, insert, narrow};
use super::{Aggregate, DocFreq, DocId, Engine, FieldName, IndexOptions, Matches, Occur, Predicate, Query};

/// With more optional clauses than this a constant-score query collects its documents once.
const MANY: usize = 8;
/// A phrase that costs more than this is worth several threads.
const LARGE: usize = 50_000;

/// One node per segment of the index. They share the statistics of the index.
pub fn plan<'a>(engine: &'a Engine, query: &'a Query, boost: f32) -> Vec<Node<'a>> {
    let parts = engine.parts.iter();
    let set = |docs: Vec<u64>, known: Option<usize>| Node::Same(Arc::new(docs), known, boost);
    match query {
        Query::MatchAll => parts
            .map(|part| {
                let docs = part.segment.len();
                let mut all = bit_set(docs);
                (0..docs).for_each(|doc| insert(&mut all, doc));
                set(all, Some(docs))
            })
            .collect(),
        Query::Labeled(_, query) => plan(engine, query, boost),
        Query::Terms(field, terms, DocFreq(doc_freq)) => {
            let fields = engine.postings(field);
            let found: Vec<Vec<Term<'_>>> =
                fields.iter().map(|field| terms.iter().filter_map(|term| (*field)?.find(term)).collect()).collect();
            let own = || terms.iter().map(|term| engine.doc_freq(&fields, term)).max();
            let doc_freq = doc_freq.or_else(own).unwrap_or_default();
            let scored = [(scored_as(terms), doc_freq)];
            let scorer = Arc::new(Scorer::new(engine.similarity(field), statistics(&fields), &scored, boost));
            let node = |terms: Vec<Term<'a>>| if terms.is_empty() { Node::Nothing } else { Node::Terms(terms, scorer.clone()) };
            found.into_iter().map(node).collect()
        }
        Query::Matching(field, pattern) => {
            let matching = |(part, field): (&Part, Option<&Field>)| {
                let mut docs = bit_set(part.segment.len());
                let field = field?;
                for term in pattern.terms(field).filter_map(|term| field.term(term)) {
                    term.all_docs(&mut docs);
                }
                Some(set(docs, None))
            };
            parts.zip(engine.postings(field)).map(|part| matching(part).unwrap_or(Node::Nothing)).collect()
        }
        Query::Phrase(field, positions, slop) => {
            // Every term counts in the idf, as often as the query names it.
            let known = engine.known(field, positions.iter().flat_map(|(_, terms)| terms).map(String::as_str));
            let statistics = statistics(&engine.postings(field));
            let scorer = Arc::new(Scorer::new(engine.similarity(field), statistics, &known, boost));
            phrases(engine, field, positions, *slop, &scorer)
        }
        Query::Graph(field, graph) => {
            let terms: BTreeSet<&str> = graph.iter().flatten().flatten().map(String::as_str).filter(|word| *word != ANY).collect();
            let terms: Vec<&str> = terms.into_iter().collect();
            let (fields, known) = (engine.postings(field), engine.known(field, terms.iter().copied()));
            let scorer = Scorer::new(engine.similarity(field), statistics(&fields), &known, boost);
            // Without positions every word is at the same one.
            let steps = u32::from(engine.index_options(field) >= IndexOptions::Positions);
            let matches = |field: Option<&Field>| {
                field.map_or(Node::Nothing, |field| Node::Scored(graph_matches(field, graph, &terms, steps, &scorer)))
            };
            fields.into_iter().map(matches).collect()
        }
        Query::Span(span) => span.score(engine, boost).into_iter().map(Node::Scored).collect(),
        Query::Boolean(clauses) => plan_boolean(engine, clauses, 0, boost),
        Query::AtLeast(minimum, clauses) => plan_boolean(engine, clauses, *minimum, boost),
        Query::DisMax(queries, tie_breaker) => {
            let nodes = queries.iter().map(|query| plan(engine, query, boost));
            per_segment(engine, nodes).map(|nodes| Node::DisMax(nodes, *tie_breaker)).collect()
        }
        Query::Exists(path) => {
            let present = |part: &'a Part| part.segment.typed.present(path, part.segment.len());
            parts
                .map(|part| {
                    present(part).map_or(Node::Nothing, |docs| {
                        let known = count(&docs);
                        set(docs, Some(known))
                    })
                })
                .collect()
        }
        Query::Embedded(path, query, aggregate) => {
            let matches = parts.zip(plan(engine, query, boost)).map(|(part, node)| parents(part, path, node, *aggregate));
            matches.map(Node::Scored).collect()
        }
        Query::Descendants(path, query) => {
            let matches = parts.zip(plan(engine, query, boost)).map(|(part, node)| descendants(part, path.as_deref(), node));
            matches.map(Node::Scored).collect()
        }
        Query::Nearest(matches, ..) => {
            let own = |part: &Part| {
                let end = part.base + narrow(part.segment.len());
                let from = matches.partition_point(|(doc, _)| *doc < part.base);
                let matches = matches.iter().skip(from).take_while(|(doc, _)| *doc < end);
                Node::Scored(matches.map(|(doc, score)| (doc - part.base, score * boost)).collect())
            };
            parts.map(own).collect()
        }
        Query::Boost(query, own) => plan(engine, query, own * boost),
        Query::Constant(query) => parts.zip(plan(engine, query, 1.0)).map(|(part, node)| constant(part, node, boost)).collect(),
        Query::Function(query, expression) => {
            let function = |(part, node): (&'a Part, _)| {
                let numbers = expression.paths().into_iter().map(|path| (path, part.segment.typed.numbers(path)));
                Node::Function(Box::new(node), expression, numbers.collect(), boost)
            };
            parts.zip(plan(engine, query, 1.0)).map(function).collect()
        }
        Query::Typed(path, predicate) => {
            let selected = parts.map(|part| part.segment.typed.select(path, predicate, boost, part.segment.len()));
            selected.map(|selected| selected_node(selected, boost)).collect()
        }
    }
}

fn phrases<'a>(engine: &'a Engine, field: &FieldName, positions: &[(u32, Vec<String>)], slop: u32, scorer: &Arc<Scorer>) -> Vec<Node<'a>> {
    let phrase = |field: Option<&'a Field>| Phrase::new(field?, positions, slop, scorer.clone());
    let node = |(part, field): (&Part, _)| match phrase(field) {
        Some(phrase) if phrase.cost() > LARGE && load::threads() > 1 => Node::Scored(phrase.all(part.segment.len())),
        phrase => phrase.map_or(Node::Nothing, Node::Phrase),
    };
    engine.parts.iter().zip(engine.postings(field)).map(node).collect()
}

/// Nodes that give how often each document has the phrase or the spans of a query, in place of
/// a score.
pub fn frequencies<'a>(engine: &'a Engine, query: &Query) -> Vec<Node<'a>> {
    match query {
        Query::Phrase(field, positions, slop) => phrases(engine, field, positions, *slop, &Arc::new(Scorer::frequency())),
        Query::Span(span) => span.frequencies(engine).into_iter().map(Node::Scored).collect(),
        _ => Vec::new(),
    }
}

/// Per segment of the index, its nodes of several planned queries.
fn per_segment<'a>(engine: &Engine, plans: impl Iterator<Item = Vec<Node<'a>>>) -> impl Iterator<Item = Vec<Node<'a>>> {
    let mut segments: Vec<Vec<Node<'a>>> = engine.parts.iter().map(|_| Vec::new()).collect();
    plans.for_each(|plan| segments.iter_mut().zip(plan).for_each(|(nodes, node)| nodes.push(node)));
    segments.into_iter()
}

fn selected_node(selected: Selected<'_>, boost: f32) -> Node<'_> {
    match selected {
        Selected::Same(docs, count) => Node::Same(Arc::new(docs), count, boost),
        Selected::Scored(matches) => Node::Scored(matches),
        Selected::Near(near) => Node::Near(near),
    }
}

fn required(occur: Occur) -> bool {
    matches!(occur, Occur::Must | Occur::Filter)
}

/// A clause of a conjunction: a range of numbers or an equality waits for [`index_or_doc_values`]
/// to choose how it finds its documents.
fn plan_required<'a>(engine: &'a Engine, query: &'a Query, boost: f32) -> Vec<Node<'a>> {
    match query {
        Query::Labeled(_, query) => plan_required(engine, query, boost),
        Query::Boost(query, own) => plan_required(engine, query, own * boost),
        Query::Typed(path, predicate @ (Predicate::Range(..) | Predicate::In(_))) => {
            let check = |part: &'a Part| match Checked::new(&part.segment.typed, path, predicate) {
                Some(checked) => Node::Check(checked, boost),
                None => selected_node(part.segment.typed.select(path, predicate, boost, part.segment.len()), boost),
            };
            engine.parts.iter().map(check).collect()
        }
        query => plan(engine, query, boost),
    }
}

/// `IndexOrDocValuesQuery`: a range or an equality checks the documents the cheapest required
/// clause leads to when it would find more than 8 times as many itself; otherwise it finds its
/// documents. mongot runs numbers, dates, strings and UUIDs so (`RangeQueryUtils.java:34-47`,
/// `EqualsQueryFactory.java:103-141`); the others are term queries, which give the same documents.
/// An optional or excluded clause gets the same lead (`BooleanScorerSupplier.java:130-172`).
fn index_or_doc_values<'a>(clauses: &mut [(Occur, Node<'a>)], docs: usize) {
    let costs: Vec<Option<usize>> = clauses.iter().map(|(occur, node)| required(*occur).then(|| node.lead_cost())).collect();
    for (clause, (_, node)) in clauses.iter_mut().enumerate() {
        let Node::Check(checked, boost) = node else {
            continue;
        };
        let lead = costs.iter().enumerate().filter(|(other, _)| *other != clause).filter_map(|(_, cost)| *cost).min();
        if lead.is_none_or(|lead| checked.cost() >> 3 <= lead) {
            *node = selected_node(checked.select(*boost, docs), *boost);
        }
    }
}

fn plan_boolean<'a>(engine: &'a Engine, clauses: &'a [(Occur, Query)], minimum: u32, boost: f32) -> Vec<Node<'a>> {
    // With a required clause every other clause is only asked about its candidates.
    let led = clauses.iter().any(|(occur, _)| required(*occur));
    let plans = clauses.iter().map(|(_, query)| if led { plan_required(engine, query, boost) } else { plan(engine, query, boost) });
    let nodes = per_segment(engine, plans);
    let filters: Vec<Option<cache::Filter>> = clauses.iter().map(|(occur, query)| cache::filter(*occur, query)).collect();
    filters.iter().flatten().for_each(|filter| cache::CACHE.on_use(filter.key()));
    let boolean = nodes.zip(&engine.parts).map(|(nodes, part)| {
        let mut clauses: Vec<_> = clauses.iter().map(|(occur, _)| *occur).zip(nodes).collect();
        cache::apply(&cache::CACHE, engine, part, &filters, &mut clauses);
        index_or_doc_values(&mut clauses, part.segment.len());
        let nothing = |node: &Node<'_>| matches!(node, Node::Nothing);
        if clauses.iter().any(|(occur, node)| required(*occur) && nothing(node)) {
            return Node::Nothing;
        }
        clauses.retain(|(_, node)| !nothing(node));
        let optional = clauses.iter().filter(|(occur, _)| *occur == Occur::Should).count();
        let least = at(minimum).max(usize::from(!clauses.iter().any(|(occur, _)| required(*occur))));
        match clauses.pop() {
            _ if optional < least => Node::Nothing,
            // A sum of one score is that score, unless it is the negative zero a function can give.
            Some((Occur::Must | Occur::Should, only)) if clauses.is_empty() && !matches!(only, Node::Function(..)) => only,
            last => {
                clauses.extend(last);
                match Sums::new(&clauses, minimum, part.segment.len()) {
                    Some(sums) => Node::Summed(sums),
                    None => Node::Boolean(Box::new(Boolean::new(clauses, minimum))),
                }
            }
        }
    });
    boolean.collect()
}

/// `ConstantScoreQuery`: every match scores the boost.
fn constant<'a>(part: &Part, node: Node<'a>, boost: f32) -> Node<'a> {
    match node {
        Node::Same(docs, count, _) => Node::Same(docs, count, boost),
        Node::Boolean(boolean) if boolean.clauses.len() > MANY && boolean.clauses.iter().all(|(occur, _)| *occur == Occur::Should) => {
            let node = Node::Boolean(boolean);
            let windows = 0..part.segment.len().div_ceil(WINDOW);
            Node::Same(Arc::new(windows.flat_map(|window| node.docs(window, &FULL)).collect()), None, boost)
        }
        node => Node::Constant(Box::new(node), boost),
    }
}

/// `ToParentBlockJoinQuery`: every document a match is embedded in gets a score.
fn parents(part: &Part, path: &str, node: Node<'_>, aggregate: Aggregate) -> Matches {
    let segment = &part.segment;
    let mut scores: BTreeMap<DocId, Vec<f64>> = BTreeMap::new();
    for (doc, score) in node.all(segment.len()) {
        if let Some(parent) = segment.parent(doc, path) {
            for parent in std::iter::once(parent).chain(segment.ancestors(parent)) {
                scores.entry(parent).or_default().push(f64::from(score));
            }
        }
    }
    scores.into_iter().map(|(doc, scores)| (doc, aggregate.of(&scores))).collect()
}

/// `ToChildBlockJoinQuery`: the embedded documents of the matches, with the score of the match.
fn descendants(part: &Part, path: Option<&str>, node: Node<'_>) -> Matches {
    let segment = &part.segment;
    let ancestors: HashMap<DocId, f32> = node.all(segment.len()).into_iter().collect();
    let is_ancestor = |doc: &DocId| match path {
        Some(path) => segment.embedded.get(doc).is_some_and(|embedded| *embedded.path == *path),
        None => !segment.embedded.contains_key(doc),
    };
    let score = |doc: DocId| segment.ancestors(doc).filter(is_ancestor).find_map(|doc| ancestors.get(&doc));
    let mut docs: Matches = segment.embedded.keys().filter_map(|doc| Some((*doc, *score(*doc)?))).collect();
    docs.sort_unstable_by_key(|(doc, _)| *doc);
    docs
}

impl Engine {
    /// The postings of a field per segment.
    pub(super) fn postings(&self, field: &FieldName) -> Vec<Option<&Field>> {
        self.parts.iter().map(|part| part.segment.fields.get(field)).collect()
    }

    /// The number of documents a term is in.
    pub(super) fn doc_freq(&self, fields: &[Option<&Field>], term: &str) -> usize {
        fields.iter().filter_map(|field| Some((*field)?.find(term)?.doc_freq())).sum()
    }
}

/// The number of documents that have the field, and its number of tokens over all documents.
pub fn statistics(fields: &[Option<&Field>]) -> (usize, u64) {
    let fields = || fields.iter().copied().flatten();
    (fields().map(|field| field.doc_count).sum(), fields().map(|field| field.sum_total_term_freq).sum())
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;

    use bson::{Bson, doc};

    use super::*;
    use crate::engine::typed::Value;

    /// 2000 documents: `a` in every 100th, `b` in every 2nd, numbers of both types, arrays, a NaN
    /// and gaps at `n`, and tokens, arrays of them and booleans at `c`.
    fn engine() -> Engine {
        let fields = doc! {"t": {"type": "string"}, "n": {"type": "number"}, "c": [{"type": "token"}, {"type": "boolean"}]};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        for id in 0..2000 {
            let words = if id % 100 == 0 {
                "a b"
            } else if id % 2 == 0 {
                "b"
            } else {
                "c"
            };
            let n = match id % 7 {
                0 => Bson::Double(f64::from(id) / 3.0),
                1 => Bson::Array(vec![Bson::Int32(id % 50), Bson::Int64(1000 + i64::from(id))]),
                2 => Bson::Double(f64::NAN),
                3 => Bson::Null,
                _ => Bson::Int64(i64::from(id)),
            };
            // Mixed with the hundreds, so that the documents with `a` have every kind.
            let c = match (id / 100 + id) % 5 {
                0 => Bson::Array(vec![Bson::String("x".to_owned()), Bson::String("q".to_owned())]),
                1 => Bson::Boolean(id % 2 == 0),
                2 => Bson::String("y".to_owned()),
                _ => Bson::String("x".to_owned()),
            };
            engine.upsert(&doc! {"_id": id, "t": words, "n": n, "c": c});
        }
        engine
    }

    /// A range under a selective required clause checks its candidates, and finds the documents
    /// and scores that finding all of its documents first gives.
    #[rstest::rstest]
    #[case::checked_under_a_rare_term("a", Occur::Filter, true)]
    #[case::checked_and_scored("a", Occur::Must, true)]
    #[case::found_under_a_common_term("b", Occur::Filter, false)]
    fn a_range_checks_the_candidates_of_a_selective_clause(#[case] word: &str, #[case] occur: Occur, #[case] checked: bool) {
        let engine = engine();
        let range =
            Query::Typed("n".to_owned(), Predicate::Range(Bound::Included(Value::Long(10)), Bound::Excluded(Value::Double(1900.5))));
        let term = Query::term(&FieldName::path("t"), word);
        // A Boolean of one clause plans as its clause, outside plan_required.
        let found_first = Query::Boolean(vec![(Occur::Must, range.clone())]);
        let query = Query::Boolean(vec![(Occur::Must, term.clone()), (occur, range)]);
        let reference = Query::Boolean(vec![(Occur::Must, term), (occur, found_first)]);
        let is_checked = |node: &Node<'_>| matches!(node, Node::Boolean(boolean) if boolean.clauses.iter().any(|(_, node)| matches!(node, Node::Check(..))));
        assert_eq!(plan(&engine, &query, 1.0).iter().any(is_checked), checked);
        assert!(!plan(&engine, &reference, 1.0).iter().any(is_checked));
        let matches = query.run(&engine);
        assert!(!matches.is_empty());
        assert_eq!(matches, reference.run(&engine));
    }

    /// An equality next to a selective required clause checks its candidates, and finds the
    /// documents and scores that finding all of its documents first gives.
    #[rstest::rstest]
    #[case::optional_under_a_rare_term("a", Occur::Should, equals("x"), true)]
    #[case::excluded_under_a_rare_term("a", Occur::MustNot, equals("x"), true)]
    #[case::required_under_a_rare_term("a", Occur::Filter, equals("x"), true)]
    #[case::in_an_array("a", Occur::Should, equals("q"), true)]
    #[case::several_values("a", Occur::Should, Predicate::In(vec![token("y"), Value::Boolean(true), token("q")]), true)]
    #[case::a_range_of_tokens("a", Occur::Should, Predicate::Range(Bound::Excluded(token("q")), Bound::Unbounded), true)]
    #[case::found_under_a_common_term("b", Occur::Should, equals("y"), false)]
    #[case::no_such_value("a", Occur::MustNot, equals("w"), false)]
    fn an_equality_checks_the_candidates_of_a_selective_clause(
        #[case] word: &str,
        #[case] occur: Occur,
        #[case] predicate: Predicate,
        #[case] checked: bool,
    ) {
        let engine = engine();
        let equals = Query::Boost(Box::new(Query::Typed("c".to_owned(), predicate)), 2.0);
        let term = Query::term(&FieldName::path("t"), word);
        // A Boolean of one clause finds all of its documents.
        let found_first = Query::Boolean(vec![(Occur::Must, equals.clone())]);
        let query = Query::Boolean(vec![(Occur::Must, term.clone()), (occur, equals)]);
        let reference = Query::Boolean(vec![(Occur::Must, term), (occur, found_first)]);
        let is_checked = |node: &Node<'_>| matches!(node, Node::Boolean(boolean) if boolean.clauses.iter().any(|(_, node)| matches!(node, Node::Check(..))));
        assert_eq!(plan(&engine, &query, 1.0).iter().any(is_checked), checked);
        assert!(!plan(&engine, &reference, 1.0).iter().any(is_checked));
        let matches = query.run(&engine);
        assert!(!matches.is_empty());
        assert_eq!(matches, reference.run(&engine));
    }

    fn token(value: &str) -> Value {
        Value::Token(value.to_owned())
    }

    /// The predicate of the `equals` operator.
    fn equals(value: &str) -> Predicate {
        Predicate::Range(Bound::Included(token(value)), Bound::Included(token(value)))
    }
}
