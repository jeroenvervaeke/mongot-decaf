use rstest::rstest;

use super::*;

#[rstest]
#[case(&["genres", "price", "t", "g"], &["t", "genres", "price", "g"])]
fn facets_are_listed_in_the_order_of_a_java_hash_map(#[case] names: &[&str], #[case] expected: &[&str]) {
    let document = to_document(names.iter().map(|name| ((*name).to_owned(), Vec::new())).collect());
    assert_eq!(document.keys().collect::<Vec<_>>(), expected);
}

#[rstest]
#[case(false, &[0, 2, 60], &[(Bson::Double(-1.0), None), (Bson::Double(1.5), Some(0)), (Bson::Double(59.0), Some(1)), (Bson::Double(60.0), None), (Bson::Double(f64::NAN), None)])]
#[case(true, &[0, 2], &[(Bson::Double(1.9), Some(0)), (Bson::Int64(2), None)])]
fn a_value_is_in_the_range_that_starts_at_or_below_it(
    #[case] int64: bool,
    #[case] edges: &[i32],
    #[case] values: &[(Bson, Option<usize>)],
) {
    let ranges = Ranges::new(&edges.iter().map(|edge| Bson::Int32(*edge)).collect::<Vec<_>>(), int64);
    for (value, expected) in values {
        assert_eq!(ranges.position(&Value::of(value).unwrap()), *expected, "{value}");
    }
}

#[test]
fn a_facet_counts_values_of_its_own_type_and_no_empty_strings() {
    let fields = doc! {"t": {"type": "stringFacet"}, "n": [{"type": "number"}, {"type": "date"}]};
    let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
    for (id, text) in ["", "", "a"].into_iter().enumerate() {
        engine.upsert(&doc! {"_id": i64::try_from(id).unwrap(), "t": text, "n": bson::DateTime::from_millis(3)});
    }
    let facets = doc! {"t": {"type": "string", "path": "t", "numBuckets": 1}, "n": {"type": "number", "path": "n", "boundaries": [0, 5]}};
    let facets = Facets::parse(&crate::bsonx::Context::root(), &doc! {"facets": facets}).unwrap();
    let hits: Matches = (0..3).map(|doc| (doc, 1.0)).collect();
    let counts = count(&facets, &engine, None, &hits, false).unwrap();
    let shown = |name: &str| counts.iter().find(|(own, _)| own == name).unwrap().1.clone();
    assert_eq!((shown("t"), shown("n")), (vec![("a".into(), 1)], vec![(0.into(), 0)]));
}

#[test]
fn a_last_boundary_above_every_long_takes_in_the_largest_long() {
    let ranges = Ranges::new(&[Bson::Int32(0), Bson::Double(1e19)], true);
    assert_eq!(ranges.position(&Value::Long(i64::MAX)), Some(0));
}

fn count_colors(kinds: &Bson) -> Result<Document, String> {
    let fields = doc! {"color": kinds};
    let definition = doc! {"mappings": {"dynamic": false, "fields": {"items": {"type": "embeddedDocuments", "fields": fields}}}};
    let mut engine = Engine::new("default", &definition);
    engine.upsert(&doc! {"_id": 1, "items": [{"color": "red"}, {"color": "blue"}, {"color": "red"}]});
    let collector = doc! {"facets": {"c": {"type": "string", "path": "items.color"}}};
    let facets = Facets::parse(&crate::bsonx::Context::root(), &collector).unwrap();
    count(&facets, &engine, Some("items"), &(0..4).map(|doc| (doc, 1.0)).collect::<Matches>(), false).map(to_document)
}

#[rstest]
#[case::a_token(bson::bson!({"type": "token"}))]
#[case::a_token_next_to_a_string_facet(bson::bson!([{"type": "stringFacet"}, {"type": "token"}]))]
fn under_a_return_scope_each_embedded_document_counts(#[case] kinds: Bson) {
    let counted = count_colors(&kinds).unwrap().to_string();
    assert!(counted.contains("red") && counted.find("red") < counted.find("blue"), "{counted}");
}

#[rstest]
#[case::a_facet_type(
    bson::bson!({"type": "stringFacet"}),
    "Field 'items.color' at embeddedDocument path 'items' must be indexed as type 'token' to perform string faceting."
)]
#[case::another_type(
    bson::bson!({"type": "string"}),
    "Cannot facet on field \"items.color\" at embedded path \"items\" because it was not indexed as a \"token\" field under that path."
)]
fn embedded_documents_need_the_plain_type(#[case] kinds: Bson, #[case] expected: &str) {
    assert_eq!(count_colors(&kinds).unwrap_err(), expected);
}

/// Strings with repeats in arrays, empty strings, gaps and several segments.
#[rstest]
fn a_string_tally_counts_what_counting_each_document_counts(#[values(1, 2, 7)] every: u32, #[values("token", "stringFacet")] kind: &str) {
    let mut engine = Engine::new("default", &doc! {"mappings": {"fields": {"s": {"type": kind}}}});
    let value = |id: i32| match id % 6 {
        0 => Bson::from(format!("v{}", id % 11)),
        1 => vec![Bson::from("a"), Bson::from("b"), Bson::from("a")].into(),
        2 => Bson::from(""),
        3 => Bson::Null,
        4 => Bson::from(7),
        _ => vec![Bson::from(format!("v{}", id % 5)), Bson::from("z")].into(),
    };
    let documents: Vec<Document> = (0..300).map(|id| doc! {"_id": id, "s": value(id)}).collect();
    let segments = documents.chunks(70).map(|chunk| engine.analyze(chunk)).collect();
    engine.merge(segments);
    let hits: Matches = crate::engine::Query::MatchAll.run(&engine).into_iter().filter(|(doc, _)| doc % every == 0).collect();
    let facet = Facets::parse(&crate::bsonx::Context::root(), &doc! {"facets": {"s": {"type": "string", "path": "s"}}}).unwrap();
    let grouping = Grouping::of_facet(&engine, &facet.facets[0].1, None).unwrap();
    let tally = || Tally { counts: vec![0; grouping.len()], outside: 0, found: Found::default() };
    let (mut at_once, mut each) = (tally(), tally());
    grouping.tally(&hits, &mut at_once);
    hits.iter().for_each(|(doc, _)| each.add(&grouping, &[*doc]));
    assert_eq!(at_once.counts, each.counts);
    assert!(each.counts.iter().any(|count| *count > 1));
}
