use bson::doc;
use rstest::rstest;

use super::*;

#[rstest]
#[case(doc! {"sort": 5}, "\"sort\" must be a document")]
#[case(doc! {"sort": {}}, "\"sort\" Sort spec must have at least one sort field defined")]
#[case(doc! {"sort": {"n": 3}}, "\"sort\" sort order must be 1 or -1")]
#[case(doc! {"sort": {"n": 0.5}}, "\"sort\" sort order must be 1 or -1")]
#[case(doc! {"sort": {"n": "descending"}}, "\"sort\" must be a Expected number or document")]
#[case(doc! {"sort": {"n": {"order": 3}}}, "\"sort.order\" sort order must be 1 or -1")]
#[case(doc! {"sort": {"n": {"noData": "highest"}}}, "\"sort\" \"order\" is required")]
#[case(doc! {"sort": {"s": {"$meta": "searchScore", "noData": "lowest"}}}, "\"sort\" at most one of [$meta, noData] may be present")]
#[case(doc! {"sort": {"n": {"order": 1, "noData": "default"}}}, "\"sort.noData\" must be one of [highest, lowest]")]
#[case(doc! {"sort": {"s": {"$meta": "textScore"}}}, "\"sort.$meta\" must be one of [searchScore]")]
#[case(doc! {"sort": {"n": {"order": 1, "invalid": 1}}}, "\"sort\" unrecognized field \"invalid\". Expected fields are: $meta, embeddedDocument, noData, order")]
fn rejects_a_malformed_sort(#[case] query: Document, #[case] message: &str) {
    let error = Sort::parse(&Context::root().child("sort"), query.get("sort").unwrap(), Version::Sort).unwrap_err();
    assert_eq!(error.to_string(), message);
}

fn sorted(sort: Document) -> Vec<i32> {
    let definition = doc! {"mappings": {"fields": {
        "v": [{"type": "number"}, {"type": "token"}, {"type": "boolean"}, {"type": "date"}],
        "q": {"type": "number", "representation": "int64"},
    }}};
    let mut engine = Engine::new("default", &definition);
    let values = [Bson::Int32(5), "abc".into(), true.into(), Bson::Null, Bson::Double(-1.5), "Abc".into(), vec![9, 1].into()];
    for (id, value) in (1..).zip(values) {
        engine.upsert(&doc! {"_id": id, "v": value, "q": id % 2});
    }
    let matches = crate::engine::Query::MatchAll.run(&engine);
    let sort = Sort::parse(&Context::root(), &Bson::Document(sort), Version::Sort).unwrap();
    let ids = |limit| {
        let hits = sort.first(&engine, None, &matches, false, |_, _| true, limit).unwrap();
        hits.iter().filter_map(|hit| engine.id_of(hit.doc)?.as_i32()).collect::<Vec<_>>()
    };
    assert_eq!(ids(3), ids(7)[..3]);
    ids(7)
}

#[rstest]
#[case(doc! {"v": 1}, &[4, 5, 7, 1, 6, 2, 3])]
#[case(doc! {"v": -1}, &[3, 2, 6, 7, 1, 5, 4])]
#[case(doc! {"v": {"order": 1, "noData": "highest"}}, &[5, 7, 1, 6, 2, 3, 4])]
#[case(doc! {"q": 1.9, "v": -1_i64}, &[2, 6, 4, 3, 7, 1, 5])]
fn orders_by_type_bracket_then_value(#[case] sort: Document, #[case] ids: &[i32]) {
    assert_eq!(sorted(sort), ids);
}

#[test]
fn a_nan_in_a_field_of_integers_is_zero_to_queries_and_lowest_to_sorts() {
    let number = doc! {"type": "number", "representation": "int64"};
    let mut engine = Engine::new("default", &doc! {"mappings": {"fields": {"n": number}}});
    [Bson::Int32(-5), Bson::Double(f64::NAN), Bson::Int32(3)].into_iter().zip(1..).for_each(|(n, id)| {
        engine.upsert(&doc! {"_id": id, "n": n});
    });
    let sort = Sort::parse(&Context::root(), &doc! {"n": 1}.into(), Version::Sort).unwrap();
    let hits = sort.first(&engine, None, &crate::engine::Query::MatchAll.run(&engine), false, |_, _| true, 9).unwrap();
    assert_eq!(hits.iter().map(|hit| hit.doc).collect::<Vec<_>>(), [1, 0, 2]);
    assert_eq!(hits[0].sort_values, [Bson::Int64(i64::MIN)]);
    let zero = crate::engine::Predicate::In(vec![Value::Long(0)]);
    assert_eq!(crate::engine::Query::Typed("n".to_owned(), zero).run(&engine), [(1, 1.0)]);
}

#[rstest]
#[case::the_same(doc! {"a": 1, "b": {"order": -1, "noData": "highest"}}, true)]
#[case::the_first_key(doc! {"a": 1}, true)]
#[case::another_direction(doc! {"a": -1}, false)]
#[case::nulls_at_the_other_end(doc! {"a": {"order": 1, "noData": "highest"}}, false)]
#[case::not_the_first_key(doc! {"b": {"order": -1, "noData": "highest"}}, false)]
#[case::one_key_more(doc! {"a": 1, "b": {"order": -1, "noData": "highest"}, "c": 1}, false)]
#[case::the_score(doc! {"a": {"$meta": "searchScore"}}, false)]
fn an_index_sort_serves_the_sorts_it_starts_with(#[case] sort: Document, #[case] expected: bool) {
    let parse = |sort: Document| Sort::parse(&Context::root(), &sort.into(), Version::Sort).unwrap();
    let index = parse(doc! {"a": 1, "b": {"order": -1, "noData": "highest"}});
    assert_eq!(parse(sort).starts(&index, |_| true), expected);
}

#[test]
fn a_path_of_another_type_has_no_values_and_one_without_a_type_is_rejected() {
    let definition = doc! {"mappings": {"fields": {"title": {"type": "string"}}}};
    let mut engine = Engine::new("default", &definition);
    engine.upsert(&doc! {"_id": 1, "title": "b"});
    engine.upsert(&doc! {"_id": 2, "title": "a"});
    let sorted = |path: &str| {
        let sort = Sort::parse(&Context::root(), &Bson::Document(doc! {path: 1}), Version::Sort).unwrap();
        sort.first(&engine, None, &vec![(0, 1.0), (1, 1.0)], false, |_, _| true, 2)
    };
    let hits = sorted("title").unwrap();
    assert_eq!(
        hits.iter().map(|hit| (hit.doc, hit.sort_values.clone())).collect::<Vec<_>>(),
        [(0, vec![Bson::MinKey]), (1, vec![Bson::MinKey])]
    );
    assert_eq!(sorted("other").unwrap_err(), "other is not indexed as sortable");
}
