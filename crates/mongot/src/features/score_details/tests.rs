use bson::doc;

use super::*;
use crate::engine::FieldName;

fn term(text: &str) -> Query {
    Query::term(&FieldName::path("f"), text)
}

fn phrase(terms: &[&str]) -> Query {
    Query::Phrase(FieldName::path("f"), (0..).zip(terms).map(|(at, term)| (at, vec![(*term).to_owned()])).collect(), 0)
}

/// Explains a query for the one document, whose `f` is "a b c".
fn explain(query: &Query) -> Explanation {
    let definition = doc! {"mappings": {"dynamic": true}};
    let mut engine = Engine::new("default", &definition);
    engine.upsert(&doc! {"_id": 0, "f": "a b c"});
    let query = Converter::new(&engine, &definition, false).convert(query, None).rewrite();
    let details = ScoreDetails { engine: &engine, query, similarity: "BM25Similarity", matches: RefCell::default() };
    details.explain(&details.query, 0, SCORED)
}

// Checked against Lucene 10.4.
#[rstest::rstest]
#[case::the_terms_are_apart(phrase(&["b", "a"]), "no matching phrase")]
#[case::a_term_is_missing(phrase(&["a", "x"]), "no matching terms")]
#[case::the_query_is_empty(Query::Boolean(vec![(Occur::MustNot, term("a"))]), "pure negative BooleanQuery")]
fn a_miss_says_why(#[case] query: Query, #[case] expected: &str) {
    assert_eq!(explain(&query).description, expected);
}

#[test]
fn an_excluded_phrase_shows_the_score_of_its_frequency() {
    let found = explain(&Query::Boolean(vec![(Occur::Must, term("a")), (Occur::MustNot, phrase(&["b", "c"]))]));
    let excluded = found.details.iter().find(|detail| !detail.matched).unwrap();
    assert_eq!(excluded.details[0].value, 1.0);
}

/// Explains a query document for the last of the documents.
fn explain_last(fields: Document, documents: &[Document], query: &Document) -> Document {
    let definition = doc! {"mappings": {"fields": fields}};
    let mut engine = Engine::new("default", &definition);
    documents.iter().for_each(|document| engine.upsert(document));
    let operator = crate::query::parse_operator(&crate::bsonx::Context::root(), query).unwrap();
    let query = operator.query(&engine).unwrap();
    ScoreDetails::new(&engine, &definition, &query, None).of(u32::try_from(documents.len() - 1).unwrap())
}

/// The details at the end of a path of positions.
fn at(explanation: &Document, path: &[usize]) -> Document {
    path.iter().fold(explanation.clone(), |found, at| found.get_array("details").unwrap()[*at].as_document().unwrap().clone())
}

// Checked against the reference.
#[rstest::rstest]
#[case::below_the_origin(1.0, 0.8, "$type:double/n:[-9223372036854775808 TO 4611686018427387904]")]
#[case::above_the_origin(3.0, 0.8, "$type:double/n:[4611686018427387905 TO 9223372036854775807]")]
#[case::not_a_number(f64::NAN, 0.0, "$type:double/n:[4611686018427387905 TO 9223372036854775807]")]
fn a_number_is_on_one_side_of_the_origin(#[case] value: f64, #[case] score: f32, #[case] half: &str) {
    let documents = [doc! {"_id": 0, "n": -100}, doc! {"_id": 1, "n": 100}, doc! {"_id": 2, "n": value}];
    let found = explain_last(doc! {"n": {"type": "number"}}, &documents, &doc! {"near": {"path": "n", "origin": 2, "pivot": 4}});
    assert_eq!((found.get_f64("value").unwrap(), found.get_array("details").unwrap().len()), (f64::from(score), 1));
    assert_eq!(at(&found, &[0, 0, 0, 1]).get_str("description").unwrap(), half);
}

#[test]
fn dates_at_two_paths_are_explained_apart() {
    let date = |millis| bson::DateTime::from_millis(millis);
    let fields = doc! {"a": {"type": "date"}, "b": {"type": "date"}};
    let query = doc! {"near": {"path": ["a", "b"], "origin": date(10), "pivot": 10}};
    assert_eq!(explain_last(fields, &[doc! {"_id": 0, "b": date(10)}], &query).get_f64("value").unwrap(), 1.0);
}

#[test]
fn the_nearest_point_of_a_document_is_shown() {
    let point = |lon: f64| doc! {"type": "Point", "coordinates": [lon, 0.0]};
    let document = doc! {"_id": 0, "g": [point(50.0), point(1.0)]};
    let query = doc! {"near": {"path": "g", "origin": point(0.0), "pivot": 1000}};
    let found = explain_last(doc! {"g": {"type": "geo"}}, &[document], &query);
    assert_eq!(at(&found, &[5]).get_f64("value").unwrap().round(), 1.0);
}

/// A query runs on a snapshot of the index, which has no vectors.
#[rstest::rstest]
#[case::every_document_has_a_vector(doc! {"v": [0.0, 1.0]}, "*:*")]
#[case::one_has_none(doc! {}, "FieldExistsQuery [field=$type:knnVector/v]")]
fn an_exact_vector_search_says_what_it_searched(#[case] other: Document, #[case] expected: &str) {
    use crate::bsonx::Context;
    use crate::definition::{IndexKind, parse};
    use crate::engine::vector::Schema;
    let definition = doc! {"mappings": {"fields": {"v": {"type": "vector", "numDimensions": 2, "similarity": "euclidean"}}}};
    let schema = Schema::from(&parse(IndexKind::Search, &definition, &Context::root()).unwrap());
    let mut engine = Engine::new("default", &definition).with_vectors(schema);
    engine.upsert(&doc! {"_id": 0, "v": [1.0, 0.0]});
    let mut second = doc! {"_id": 1};
    second.extend(other);
    engine.upsert(&second);
    let query = doc! {"vectorSearch": {"path": "v", "queryVector": [1.0, 0.0], "exact": true, "limit": 1}};
    let query = crate::query::parse_operator(&Context::root(), &query).unwrap().query(&engine).unwrap();
    let details = ScoreDetails::new(&engine.snapshot(), &definition, &query, None).of(0);
    assert_eq!(at(&details, &[0]).get_str("description").unwrap(), expected);
}

#[test]
fn a_filter_is_explained_as_one_query() {
    let both = doc! {"compound": {"should": [{"text": {"path": "f", "query": "a"}}, {"text": {"path": "f", "query": "b"}}]}};
    let query = doc! {"compound": {"filter": [both], "should": [{"text": {"path": "f", "query": "c"}}]}};
    let found = explain_last(doc! {"f": {"type": "string"}}, &[doc! {"_id": 0, "f": "a b c"}], &query);
    let filter = at(&found, &[0, 1]);
    let text = "ScoreDetailsWrapped ($type:string/f:a) ScoreDetailsWrapped ($type:string/f:b)";
    assert_eq!((filter.get_str("description").unwrap(), filter.get_array("details").unwrap().len()), (text, 0));
}

// Checked against the reference: a multi-term query is a `SpanOrQuery` of its terms, even of one.
#[rstest::rstest]
#[case::a_term(doc! {"term": {"path": "s", "query": "Brown"}}, "$type:string/s:brown")]
#[case::a_fuzzy_term(doc! {"term": {"path": "s", "query": "Brown", "fuzzy": {}}}, "spanOr([spanOr([$type:string/s:brown])])")]
#[case::a_wildcard(doc! {"term": {"path": "s", "query": "br*", "wildcard": true}}, "spanOr([spanOr([$type:string/s:brown])])")]
#[case::an_or_of_one_term(doc! {"or": {"clauses": [{"term": {"path": "s", "query": "Brown"}}]}}, "spanOr([$type:string/s:brown])")]
fn a_span_is_written_as_the_reference_builds_it(#[case] span: Document, #[case] expected: &str) {
    let fields = doc! {"s": {"type": "string"}};
    let found = explain_last(fields, &[doc! {"_id": 0, "s": "brown"}], &doc! {"span": span});
    assert_eq!(found.get_str("description").unwrap(), format!("weight({expected} in 0) [BM25Similarity], result of:"));
}
