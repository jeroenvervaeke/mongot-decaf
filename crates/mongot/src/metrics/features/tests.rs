use bson::{Document, doc};

use super::*;

fn names(features: BTreeSet<String>) -> Vec<String> {
    features.into_iter().collect()
}

#[test]
fn a_compound_query_counts_each_feature_once() {
    let query = doc! {
        "compound": {
            "must": [{"text": {"query": "a", "path": {"wildcard": "*"}, "synonyms": "s"}}],
            "should": {"text": {"query": "b", "path": "p", "fuzzy": {}, "score": {"boost": {"path": "n"}}}},
            "filter": [{"term": {"query": "c", "path": "p", "prefix": true}}],
        },
        "highlight": {"path": "p"},
        "sort": {"a": 1, "b": {"order": -1, "noData": "highest"}, "score": {"$meta": "searchScore"}},
        "concurrent": true,
    };
    let expected = [
        "compound",
        "concurrent",
        "fuzzy",
        "highlighting",
        "pathBoost",
        "sort",
        "sort_noData_highest",
        "sort_noData_lowest",
        "synonyms",
        "termPrefix",
        "text",
        "textSynonyms",
        "textSynonymsWithoutMatchCriteria",
        "valueBoost",
        "wildcardPaths",
    ];
    assert_eq!(names(search_features(&query)), expected);
}

#[test]
fn a_vector_search_counts_its_kind_its_vector_and_its_filter() {
    let body = doc! {"queryVector": [1.0], "numCandidates": 10, "filter": {"$and": [{"a": {"$gt": 1, "$lt": 3}}, {"b": 2}, {"c": {"$not": {"$in": [1]}}}]}};
    let mut found = BTreeSet::new();
    criteria(&body, &mut found);
    let expected = [
        "approximate",
        "vectorSearch_filter",
        "vectorSearch_operator_closedRange",
        "vectorSearch_operator_eq",
        "vectorSearch_operator_in",
        "vectorSearch_operator_not",
        "vectorSearch_queryVector_array",
    ];
    assert_eq!(names(found), expected);
}

#[test]
fn the_filter_of_knn_beta_counts_the_operators_inside_compound_ones() {
    let query = doc! {"knnBeta": {"vector": [1.0], "path": "v", "k": 1, "filter": {"compound": {"must": [{"span": {"term": {"path": "p", "query": "x"}}}, {"compound": {"should": [{"range": {"path": "n", "gt": 1}}]}}]}}}};
    let expected = ["knnBeta", "knn_beta_filter_range", "knn_beta_filter_spanTerm", "valueBoost"];
    assert_eq!(names(search_features(&query)), expected);
}

#[test]
fn every_name_is_shown_from_the_start() {
    register();
    let shown = crate::metrics::render().lines().filter(|line| line.starts_with("mongot_index_stats_query_feature_total{")).count();
    assert_eq!(shown, 166);
}

#[test]
fn a_vector_search_is_concurrent_unless_it_says_not_to() {
    let is_concurrent = |body: Document| Features::of_vector_search(&body, false).0.contains("concurrent");
    assert!(is_concurrent(doc! {"queryVector": [1.0], "exact": true}));
    assert!(!is_concurrent(doc! {"queryVector": [1.0], "exact": true, "concurrent": false}));
}
