use super::*;
use crate::bsonx::Context;
use crate::features::facet::Facets;

fn aggregate(facets: Document) -> Result<Document, String> {
    let definition = doc! {"mappings": {"fields": {"genre": {"type": "token"}, "price": {"type": "number"}}}};
    let mut engine = Engine::new("default", &definition);
    let rows = [("a", doc! {"price": 1.5}), ("b", doc! {"price": [2, 3]}), ("a", doc! {"price": 4}), ("b", doc! {})];
    for (id, (genre, row)) in (1..).zip(rows) {
        let mut document = doc! {"_id": id, "genre": genre};
        document.extend(row);
        engine.upsert(&document);
    }
    let facets = Facets::parse(&Context::root(), &doc! {"facets": facets}).map_err(|e| e.to_string())?.facets;
    let members: Vec<Member> = (0..engine.max_doc()).zip(0..).map(|(rank, doc)| Member { doc, rank, multiple: false }).collect();
    let input = Input { engine: &engine, definition: &definition, return_stored_source: false, sort_values: None };
    input.validate(&facets)?;
    input.to_document(&facets, &members)
}

#[test]
fn sums_skip_documents_with_several_values_and_extremes_do_not() {
    let metrics =
        doc! {"s": {"type": "sum", "path": "price"}, "hi": {"type": "max", "path": "price"}, "l": {"type": "last", "path": "price"}};
    let found = aggregate(doc! {"g": {"type": "string", "path": "genre", "aggregations": metrics}}).unwrap();
    let expected = doc! {"g": {"buckets": [{"_id": "a", "s": 5.5, "hi": 4.0, "l": 4.0}, {"_id": "b", "s": 0.0, "hi": 3.0, "l": null}]}};
    assert_eq!(found, expected);
}

#[test]
fn nested_facets_split_the_buckets_around_them() {
    let nested = doc! {"g": {"type": "string", "path": "genre", "aggregations": {"n": {"type": "count"}}}};
    let found = aggregate(doc! {"p": {"type": "number", "path": "price", "boundaries": [0, 3], "facets": nested}}).unwrap();
    let expected = doc! {"p": {"buckets": [{"_id": 0, "count": {"total": 2_i64}, "g": {"buckets": [{"_id": "a", "n": 1_i64}, {"_id": "b", "n": 1_i64}]}}]}};
    assert_eq!(found, expected);
}

#[test]
fn a_shard_without_matches_names_the_metrics_as_the_others() {
    let definition = doc! {"mappings": {"fields": {"n": {"type": "number"}}}};
    let mut engine = Engine::new("default", &definition);
    engine.upsert(&doc! {"_id": 1, "n": 1});
    let metrics = doc! {"f": {"type": "first", "path": "n"}, "s": {"type": "sum", "path": "n"}};
    let facets = doc! {"b": {"type": "number", "path": "n", "boundaries": [0, 2], "aggregations": metrics}};
    let facets = Facets::parse(&Context::root(), &doc! {"facets": facets}).unwrap().facets;
    let names = |members: &[Member], values| {
        let input = Input { engine: &engine, definition: &definition, return_stored_source: false, sort_values: Some(values) };
        input.to_rows(&facets, members).unwrap()[0].keys().cloned().collect::<Vec<_>>()
    };
    let sum = "m4".to_owned();
    assert!(names(&[Member { doc: 0, rank: 0, multiple: false }], vec![vec![1.into()]]).contains(&sum));
    assert!(names(&[], Vec::new()).contains(&sum));
}

// The reference fails on the score key of the reversed relevance only when a first or last
// metric takes a document: not without buckets, nor for buckets without documents.
#[rstest::rstest]
#[case(&[0], true)]
#[case(&[], false)]
#[case(&[1], false)]
fn a_first_metric_takes_only_the_documents_of_its_buckets(#[case] docs: &[u32], #[case] taken: bool) {
    let definition = doc! {"mappings": {"fields": {"n": {"type": "number"}}}};
    let mut engine = Engine::new("default", &definition);
    engine.upsert(&doc! {"_id": 1, "n": 1});
    engine.upsert(&doc! {"_id": 2, "n": 5});
    let metrics = doc! {"f": {"type": "first", "path": "n"}};
    let facets = doc! {"b": {"type": "number", "path": "n", "boundaries": [0, 2], "aggregations": metrics}};
    let facets = Facets::parse(&Context::root(), &doc! {"facets": facets}).unwrap().facets;
    let members: Vec<Member> = docs.iter().enumerate().map(|(rank, doc)| Member { doc: *doc, rank, multiple: false }).collect();
    let input = Input { engine: &engine, definition: &definition, return_stored_source: false, sort_values: None };
    assert_eq!(input.takes_ordered(&facets, &members).unwrap(), taken);
}
