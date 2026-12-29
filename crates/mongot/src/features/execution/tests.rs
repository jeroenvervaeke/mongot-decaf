//! Tests of [`Execution`](super::Execution).

use rstest::rstest;

use super::*;
use crate::java::NO_MESSAGE;

const EXPANDED: &str = "query has expanded into too many sub-queries internally: maxClauseCount is set to 1024";
const NESTED: &str = "Query contains too many nested clauses; maxClauseCount is set to 1024";

/// The number of rows, or the error text, on the stack that commands have.
fn rows(query: Document) -> Result<usize, String> {
    crate::on_command_stack(move || {
        let fields = doc! {"title": {"type": "string"}, "year": {"type": "number"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        engine.upsert(&doc! {"_id": 1, "title": "w0 w1", "year": 1972});
        // Without it every document is in every range, which the rewrite sees.
        engine.upsert(&doc! {"_id": 2, "title": "other"});
        let options = RowOptions { sequence_tokens: false, intermediate: false, omit_rows: false, explained: false };
        let mut execution = Execution::new(SearchQuery::parse(query.clone()).map_err(|e| e.to_string())?, &engine, options, 1024)?;
        execution.start(10, None)?;
        Ok(execution.rows(10)?.len())
    })
}

#[test]
fn finding_the_best_hits_is_timed() {
    let searches = || crate::metrics::index::INDEXES.top_docs.count();
    let before = searches();
    assert_eq!(rows(word(0)), Ok(1));
    assert!(searches() > before);
}

fn word(at: usize) -> Document {
    doc! {"text": {"path": "title", "query": format!("w{at}")}}
}

fn from_year(at: usize) -> Document {
    doc! {"range": {"path": "year", "gte": i64::try_from(at).unwrap()}}
}

/// `count` clauses in one `compound`, or spread over four in another one.
fn clauses(count: usize, clause: fn(usize) -> Document, nested: bool) -> Document {
    let some = |from: usize, to: usize| doc! {"compound": {"should": (from..to).map(clause).collect::<Vec<_>>()}};
    if !nested {
        return some(0, count);
    }
    // `must` around `should` keeps the rewrite from making one compound of them.
    let parts = (0..4).map(|part| some(part * count / 4, (part + 1) * count / 4));
    doc! {"compound": {"must": parts.collect::<Vec<_>>()}}
}

/// The numbers are those that the reference was measured to allow.
#[rstest]
#[case::one_compound(clauses(1024, word, false), Ok(1))]
#[case::one_compound_with_one_more(clauses(1025, word, false), Err(EXPANDED))]
#[case::compounds_in_a_compound(clauses(1025, word, true), Ok(0))]
#[case::compounds_in_a_compound_with_one_more(clauses(1026, word, true), Err(NESTED))]
#[case::ranges_are_two_lucene_queries(clauses(512, from_year, true), Ok(1))]
#[case::ranges_with_one_more(clauses(513, from_year, true), Err(NESTED))]
#[case::equal_clauses_are_one_after_the_rewrite(clauses(2000, |at| word(at / 4 % 250), true), Ok(0))]
fn a_query_has_as_many_clauses_as_lucene_allows(#[case] query: Document, #[case] expected: Result<usize, &str>) {
    assert_eq!(rows(query), expected.map_err(str::to_owned));
}

#[rstest]
#[case::query_string(query_string("a ", 1025), "': too many boolean clauses")]
#[case::one_pattern_on_many_paths(
    doc! {"term": {"path": (0..3000).map(|at| format!("p{at}")).collect::<Vec<_>>(), "query": "(a|b)?".repeat(60), "regex": true}},
    EXPANDED
)]
#[case::groups(query_string("(", 5000), NO_MESSAGE)]
fn a_query_that_is_too_large_gets_an_error(#[case] query: Document, #[case] expected: &str) {
    let error = rows(query).unwrap_err();
    assert!(error.ends_with(expected), "{error}");
}

fn query_string(text: &str, times: usize) -> Document {
    doc! {"queryString": {"defaultPath": "title", "query": text.repeat(times)}}
}

#[rstest]
#[case::must("must")]
#[case::should("should")]
#[case::filter("filter")]
// Takes minutes when the rewrite needs a pass over the whole query for every level.
#[case::must_not("mustNot")]
fn compounds_can_be_nested_as_deep_as_in_the_reference(#[case] clause: &str) {
    let nested = (0..700).fold(word(0), |inner, _| doc! {"compound": {clause: inner}});
    assert_eq!(rows(nested), Ok(1));
}

#[test]
fn a_phrase_is_not_highlighted_over_a_word_that_was_removed_between_two_values() {
    let text = doc! {"type": "string", "analyzer": "lucene.english"};
    let mut engine = Engine::new("default", &doc! {"mappings": {"fields": {"f": text}}});
    // The word that is removed from the end of the first value keeps its position.
    engine.upsert(&doc! {"_id": 1, "f": ["apple pie the", "apple tart pie apple"]});
    let query = doc! {"phrase": {"path": "f", "query": "pie apple"}, "highlight": {"path": "f"}};
    let options = RowOptions { sequence_tokens: false, intermediate: false, omit_rows: false, explained: false };
    let mut execution = Execution::new(SearchQuery::parse(query.clone()).unwrap(), &engine, options, 1024).unwrap();
    execution.start(10, None).unwrap();
    let row = Document::try_from(&execution.rows(10).unwrap()[0]).unwrap();
    let passages = row.get_array("$searchHighlights").unwrap().iter().filter_map(Bson::as_document);
    let texts = passages.flat_map(|passage| passage.get_array("texts").unwrap()).filter_map(Bson::as_document);
    let hits = texts.filter(|text| text.get_str("type").is_ok_and(|kind| kind == "hit")).map(|text| text.get_str("value").unwrap());
    assert_eq!(hits.collect::<Vec<_>>(), ["pie", "apple"]);
}

/// Runs a query on root documents with embedded ones: the scores of the hits, or the error.
fn scores(query: &Document) -> Result<Vec<f32>, String> {
    let items = doc! {"type": "embeddedDocuments", "dynamic": true, "storedSource": true};
    let fields = doc! {"items": items, "n": {"type": "number"}, "s": {"type": "string"}};
    let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
    for id in 0..24 {
        engine.upsert(&doc! {"_id": id, "n": id, "items": [{"a": 1}, {"a": 2}]});
    }
    let options = RowOptions { sequence_tokens: false, intermediate: false, omit_rows: false, explained: false };
    let query = SearchQuery::parse(query.clone()).map_err(|e| e.to_string())?;
    query.validate(false)?;
    let mut execution = Execution::new(query, &engine, options, 1024)?;
    execution.start(2, None)?;
    Ok(execution.hits.map(|hit| hit.score).collect())
}

const UNSTORED: &str = "storedSource is not configured for this index. For queries on 'embeddedDocument' fields with 'storedSource', \
                        the 'returnScope' option must be populated";

// Checked against the reference.
#[rstest]
#[case::the_term_of_root_documents_scores(doc! {}, Ok(vec![0.009_183_048; 2]))]
#[case::a_path_outside_dynamic_embedded_documents_has_no_values(
    doc! {"returnScope": {"path": "items"}, "returnStoredSource": true, "sort": {"n": 1}, "facet": {"facets": {"a": {"type": "number", "path": "items.a", "boundaries": [0, 9]}}}}, Ok(vec![0.004_662_045_3; 2])
)]
#[case::the_stored_source_is_checked_before_the_operator(
    doc! {"returnStoredSource": true, "facet": {"operator": {"range": {"path": "s", "gt": 1}}}}, Err(UNSTORED)
)]
#[case::the_return_scope_is_checked_before_the_paths(
    doc! {"returnScope": {"path": "items"}, "facet": {"operator": {"exists": {"path": "n"}}}},
    Err("Set returnStoredSource to true if returnScope is non-empty")
)]
fn facets_on_an_index_with_embedded_documents(#[case] options: Document, #[case] expected: Result<Vec<f32>, &str>) {
    let mut query = doc! {"facet": {"facets": {"n": {"type": "number", "path": "n", "boundaries": [0, 9]}}}};
    for (name, option) in options {
        match (name.as_str(), option) {
            ("facet", Bson::Document(facet)) => query.get_document_mut("facet").unwrap().extend(facet),
            (_, option) => drop(query.insert(name, option)),
        }
    }
    assert_eq!(scores(&query), expected.map_err(str::to_owned));
}
