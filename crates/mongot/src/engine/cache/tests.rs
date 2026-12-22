use std::ops::Bound;

use bson::{Document, doc};
use rstest::rstest;

use super::*;
use crate::engine::FieldName;
use crate::engine::typed::Value;

/// Two segments of 12 000 documents, large enough to cache: `a` in every 50th at `t`, `b` in every
/// other one, and the numbers 0 to 999 at `n`.
fn engine() -> Engine {
    let mut engine = Engine::new("default", &doc! {"mappings": {"fields": {"t": {"type": "string"}, "n": {"type": "number"}}}});
    let words = |id: i32| {
        if id % 50 == 0 {
            "a b"
        } else if id % 2 == 0 {
            "b"
        } else {
            "c"
        }
    };
    let documents: Vec<Document> = (0..24_000).map(|id| doc! {"_id": id, "t": words(id), "n": id % 1000}).collect();
    let segments = documents.chunks(12_000).map(|chunk| engine.analyze(chunk)).collect();
    engine.merge(segments);
    engine
}

/// A range from `low` on 500 of the numbers. Each test has its own, so that their uses do not add
/// up in the cache of the process.
fn range(low: i64) -> Query {
    Query::Typed("n".to_owned(), Predicate::Range(Bound::Included(Value::Long(low)), Bound::Excluded(Value::Long(low + 500))))
}

/// The query, and the same one with the range in a boolean query of its own, which is never cached.
fn queries(word: &str, occur: Occur, low: i64) -> (Query, Query) {
    let term = Query::term(&FieldName::path("t"), word);
    let query = Query::Boolean(vec![(Occur::Must, term.clone()), (occur, range(low))]);
    (query, Query::Boolean(vec![(Occur::Must, term), (occur, Query::Boolean(vec![(Occur::Must, range(low))]))]))
}

#[rstest]
#[case::filter_under_a_common_term("b", Occur::Filter, 100, true)]
#[case::excluded_under_a_common_term("b", Occur::MustNot, 200, true)]
#[case::too_costly_for_a_rare_term("a", Occur::Filter, 300, false)]
fn a_cached_range_finds_what_an_uncached_one_finds(#[case] word: &str, #[case] occur: Occur, #[case] low: i64, #[case] cached: bool) {
    let engine = engine();
    let (query, reference) = queries(word, occur, low);
    for _ in 0..BOOLEAN_USES + 2 {
        let matches = query.clone().run(&engine);
        assert!(!matches.is_empty());
        assert_eq!(matches, reference.clone().run(&engine));
    }
    let filter = filter(occur, &range(low)).unwrap();
    assert!(engine.parts.iter().all(|part| CACHE.get(part, filter.key()).is_some() == cached));
}

#[test]
fn a_range_is_cached_once_it_has_been_used_often_enough_lately() {
    let cache = FilterCache::default();
    for _ in 1..BOOLEAN_USES {
        cache.on_use("r");
    }
    assert!(!cache.should_cache("r", BOOLEAN_USES));
    cache.on_use("r");
    assert!(cache.should_cache("r", BOOLEAN_USES));
    (0..HISTORY).for_each(|other| cache.on_use(&other.to_string()));
    assert!(!cache.should_cache("r", BOOLEAN_USES));
}

/// The documents cached for a segment are never given for another one, even one under the same
/// key, as a segment that changed would be.
#[test]
fn a_changed_segment_never_serves_the_documents_of_the_old_one() {
    let engine = engine();
    let cache = FilterCache::default();
    let old = engine.parts.first().unwrap();
    cache.put(old, "r", Cached { docs: Arc::new(vec![u64::MAX; 4]), count: 256 });
    assert_eq!(cache.get(old, "r").map(|cached| cached.count), Some(256));
    let mut changed = Part::new(engine.analyze(&[doc! {"_id": 1, "n": 1}]));
    changed.key = old.key;
    assert!(cache.get(&changed, "r").is_none());
}

/// A query whose documents changed after they were cached finds the new ones.
#[test]
fn a_cached_range_follows_the_changes_of_the_index() {
    let mut engine = engine();
    let (query, reference) = queries("b", Occur::Filter, 400);
    (0..=BOOLEAN_USES).for_each(|_| drop(query.clone().run(&engine)));
    let filter = filter(Occur::Filter, &range(400)).unwrap();
    assert!(engine.parts.iter().all(|part| CACHE.get(part, filter.key()).is_some()));
    // A third of the documents move into the range, in a segment that merges with the others.
    let changed: Vec<Document> = (0..24_000).step_by(3).map(|id| doc! {"_id": id, "t": "b", "n": 450}).collect();
    let segment = engine.analyze(&changed);
    engine.merge(vec![segment]);
    while let Some(merge) = engine.next_merge() {
        engine.install(merge.run());
    }
    for _ in 0..2 {
        assert_eq!(query.clone().run(&engine), reference.clone().run(&engine));
    }
}

#[test]
fn the_least_recently_used_range_goes_when_the_cache_is_full() {
    let engine = engine();
    let cache = FilterCache::default();
    let part = engine.parts.first().unwrap();
    let docs = Arc::new(vec![0; 12_000 / 64]);
    for query in 0..=MAX_QUERIES {
        cache.put(part, &query.to_string(), Cached { docs: docs.clone(), count: 0 });
        if query == 1 {
            assert!(cache.get(part, "0").is_some());
        }
    }
    assert_eq!(cache.size().0, MAX_QUERIES);
    assert!(cache.get(part, "0").is_some());
    assert!(cache.get(part, "1").is_none());
}

/// The uses after which Lucene caches the query that mongot builds for a filter.
#[rstest]
#[case::a_range_of_numbers(Predicate::Range(Bound::Included(Value::Long(1)), Bound::Unbounded), Some(BOOLEAN_USES))]
#[case::an_equal_date(Predicate::Range(Bound::Included(Value::Date(1)), Bound::Included(Value::Date(1))), Some(BOOLEAN_USES))]
#[case::an_equal_string(Predicate::Range(Bound::Included(token("a")), Bound::Included(token("a"))), Some(USES))]
#[case::a_range_of_strings(Predicate::Range(Bound::Unbounded, Bound::Excluded(token("a"))), Some(USES))]
#[case::an_equal_object_id(Predicate::Range(Bound::Included(Value::ObjectId([1; 12])), Bound::Included(Value::ObjectId([1; 12]))), None)]
#[case::a_range_of_object_ids(Predicate::Range(Bound::Included(Value::ObjectId([1; 12])), Bound::Unbounded), Some(USES))]
#[case::an_equal_boolean(Predicate::Range(Bound::Included(Value::Boolean(true)), Bound::Included(Value::Boolean(true))), None)]
#[case::an_equal_null(Predicate::Range(Bound::Included(Value::Null), Bound::Included(Value::Null)), None)]
#[case::one_string_in(Predicate::In(vec![token("a")]), None)]
#[case::strings_in(Predicate::In(vec![token("a"), token("b")]), Some(BOOLEAN_USES))]
#[case::one_number_in(Predicate::In(vec![Value::Long(1)]), Some(BOOLEAN_USES))]
fn a_filter_is_cached_after_the_uses_of_its_lucene_query(#[case] predicate: Predicate, #[case] uses: Option<usize>) {
    let query = Query::Typed("p".to_owned(), predicate);
    assert_eq!(filter(Occur::Filter, &query).map(|filter| filter.uses), uses);
    assert!(filter(Occur::Should, &query).is_none());
}

fn token(value: &str) -> Value {
    Value::Token(value.to_owned())
}
