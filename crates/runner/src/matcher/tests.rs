use bson::{Bson, doc};
use rstest::rstest;

use super::*;
use crate::template::Template;

fn template(src: &str) -> Template {
    Template::from_yaml(&serde_norway::from_str(src).unwrap()).unwrap()
}

fn bson(json: &str) -> Bson {
    Bson::try_from(serde_json::from_str::<serde_json::Value>(json).unwrap()).unwrap()
}

fn check(expected: &str, actual: &str) -> Result<Seen, Mismatch> {
    let captures = Captures::default();
    Matcher::new(&captures, GoldenMode::Record).check(
        &template(expected),
        Some(&bson(actual)),
        &Path::root("reply"),
    )
}

#[rstest]
#[case("{ok: 1}", r#"{"ok": 1}"#)]
#[case("{ok: 1.0}", r#"{"ok": 1.0}"#)]
#[case("{a: {$$type: long}}", r#"{"a": {"$numberLong": "3"}}"#)]
#[case("{a: {$$absent: true}}", r#"{}"#)]
#[case("{a: {$$any: true}}", r#"{"a": null}"#)]
#[case("{a: {$$ne: {$numberLong: '0'}}}", r#"{"a": {"$numberLong": "4"}}"#)]
#[case("{a: {$$gte: 2}}", r#"{"a": 2}"#)]
#[case("{a: {$$contains: ell}}", r#"{"a": "hello"}"#)]
#[case("{a: {$$regex: '^h.*o$'}}", r#"{"a": "hello"}"#)]
#[case("{a: {$$len: 2}}", r#"{"a": [1, 2]}"#)]
#[case("{a: {$$gte: 2, $$lte: 8}}", r#"{"a": 5}"#)]
#[case("{a: {$$partial: {b: 1}}}", r#"{"a": {"b": 1, "c": 2}}"#)]
#[case("{a: [1, {$$rest: true}]}", r#"{"a": [1, 2, 3]}"#)]
#[case(
    "{a: {$$unordered: [{_id: 2}, {_id: 1}]}}",
    r#"{"a": [{"_id": 1}, {"_id": 2}]}"#
)]
#[case(
    "{a: {$$unordered: [{_id: {$$type: int}}, {_id: 1}]}}",
    r#"{"a": [{"_id": 1}, {"_id": 2}]}"#
)]
#[case("{a: {$$oneOf: [1, 2]}}", r#"{"a": 2}"#)]
#[case("{a: {$numberDouble: 'NaN'}}", r#"{"a": {"$numberDouble": "NaN"}}"#)]
#[case("{a: {$$oneOf: [{b: 1}, {$$type: string}]}}", r#"{"a": "x"}"#)]
fn matches(#[case] expected: &str, #[case] actual: &str) {
    check(expected, actual).unwrap();
}

#[rstest]
#[case("{ok: 1}", r#"{"ok": 1.0}"#, "reply.ok")]
#[case("{ok: 1}", r#"{"ok": 1, "extra": 2}"#, "reply.extra")]
#[case("{a: {$$absent: true}}", r#"{"a": 1}"#, "reply.a")]
#[case("{a: {$$gte: 2}}", r#"{"a": {"$numberLong": "3"}}"#, "reply.a")]
#[case("{a: [1]}", r#"{"a": [1, 2]}"#, "reply.a")]
#[case("{a: [1, 2]}", r#"{"a": [1]}"#, "reply.a.1")]
#[case(
    "{a: {$$unordered: [{_id: 1}]}}",
    r#"{"a": [{"_id": 1}, {"_id": 2}]}"#,
    "reply.a"
)]
#[case(
    "{a: {$$partial: {b: {c: 1}}}}",
    r#"{"a": {"b": {"c": 1, "d": 1}}}"#,
    "reply.a.b.d"
)]
#[case("{a: {$$oneOf: [1, 2]}}", r#"{"a": 3}"#, "reply.a")]
#[case("{a: {$numberDouble: 'NaN'}}", r#"{"a": 1.0}"#, "reply.a")]
fn mismatches_name_the_path(#[case] expected: &str, #[case] actual: &str, #[case] path: &str) {
    assert_eq!(check(expected, actual).unwrap_err().path, path);
}

#[test]
fn refs_match_the_captured_value_strictly() {
    let mut captures = Captures::default();
    captures.insert("cid".to_owned(), Bson::Int64(5));
    let m = Matcher::new(&captures, GoldenMode::Record);
    let expected = template("{id: {$$ref: cid}}");
    m.check(
        &expected,
        Some(&Bson::Document(doc! {"id": 5_i64})),
        &Path::root("r"),
    )
    .unwrap();
    m.check(
        &expected,
        Some(&Bson::Document(doc! {"id": 5_i32})),
        &Path::root("r"),
    )
    .unwrap_err();
}

#[test]
fn goldens_inside_unordered_are_keyed_by_id() {
    let seen = check(
        "{b: {$$unordered: [{_id: 1, s: {$$golden: true}}, {_id: 2, s: {$$golden: true}}]}}",
        r#"{"b": [{"_id": 2, "s": 0.5}, {"_id": 1, "s": 0.25}]}"#,
    )
    .unwrap();
    assert_eq!(
        seen,
        vec![
            ("reply.b[_id=1].s".to_owned(), Bson::Double(0.25)),
            ("reply.b[_id=2].s".to_owned(), Bson::Double(0.5)),
        ]
    );
}

#[test]
fn golden_check_compares_with_recorded_values_and_tolerance() {
    let captures = Captures::default();
    let mut values = GoldenValues::new();
    values.insert("reply.s".to_owned(), Bson::Double(1.0));
    let m = Matcher::new(&captures, GoldenMode::Check(&values));
    let one_ulp_up = Bson::Document(doc! {"s": f64::from_bits(1.0_f64.to_bits() + 1)});
    m.check(
        &template("{s: {$$golden: true}}"),
        Some(&one_ulp_up),
        &Path::root("reply"),
    )
    .unwrap_err();
    m.check(
        &template("{s: {$$golden: {tolerance: {ulps: 4}}}}"),
        Some(&one_ulp_up),
        &Path::root("reply"),
    )
    .unwrap();
    m.check(
        &template("{t: {$$golden: true}}"),
        Some(&Bson::Document(doc! {"t": 1})),
        &Path::root("reply"),
    )
    .unwrap_err();
}

#[rstest]
#[case("3", 3, true)]
#[case("3.0", 3, true)]
#[case("{$numberLong: '3'}", 3, true)]
#[case("{$$gte: 1}", 3, true)]
#[case("{$$lt: 1}", 3, false)]
#[case("4", 3, false)]
#[case("{$$oneOf: [143, 1]}", 1, true)]
#[case("{$$oneOf: [143, 1]}", 0, false)]
fn runner_numbers_compare_by_value(#[case] expected: &str, #[case] actual: i64, #[case] ok: bool) {
    let captures = Captures::default();
    let m = Matcher::new(&captures, GoldenMode::Record);
    assert_eq!(
        m.check_number(&template(expected), actual, &Path::root("count"))
            .is_ok(),
        ok
    );
}
