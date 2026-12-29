use bson::doc;
use serde::Deserialize;

use super::*;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Search,
    VectorSearch,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Index {
    name: String,
    #[serde(default)]
    num_partitions: Option<i32>,
    #[serde(rename = "type")]
    kind: Option<Kind>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Command {
    user_command: Document,
    #[serde(default)]
    indexes: Vec<Index>,
    #[serde(rename = "collectionUUID", deserialize_with = "uuid", default)]
    collection_uuid: bson::Uuid,
    raw: Option<Raw>,
}

fn error(document: Document) -> String {
    from_document::<Command>(&Context::root(), &document).unwrap_err().to_string()
}

#[rstest::rstest]
#[case::missing(doc! {}, "\"userCommand\" is required")]
#[case::null(doc! {"userCommand": null}, "\"userCommand\" is required")]
#[case::wrong_type(doc! {"userCommand": 5}, "\"userCommand\" must be a document")]
#[case::nested_missing(doc! {"userCommand": {}, "indexes": [{}]}, "\"indexes[0].name\" is required")]
#[case::nested_type(doc! {"userCommand": {}, "indexes": [{"name": "a"}, {"name": 1}]}, "\"indexes[1].name\" must be a string")]
#[case::not_array(doc! {"userCommand": {}, "indexes": "x"}, "\"indexes\" must be a array")]
#[case::overflow(doc! {"userCommand": {}, "indexes": [{"name": "a", "numPartitions": 1_i64 << 40}]}, "\"indexes[0].numPartitions\" overflowed, must fit in a 32 bit integer")]
#[case::fraction(doc! {"userCommand": {}, "indexes": [{"name": "a", "numPartitions": 1.5}]}, "\"indexes[0].numPartitions\" must be an integer")]
#[case::variant(doc! {"userCommand": {}, "indexes": [{"name": "a", "type": "x"}]}, "\"indexes[0].type\" must be one of [search, vectorSearch]")]
#[case::unknown(doc! {"userCommand": {}, "zzz": 1, "aaa": 1}, "unrecognized fields [\"aaa\", \"zzz\"]. Expected fields are: collectionUUID, indexes, raw, userCommand")]
#[case::unknown_nested(doc! {"userCommand": {}, "indexes": [{"name": "a", "x": 1}]}, "\"indexes[0]\" unrecognized field \"x\". Expected fields are: name, numPartitions, type")]
#[case::uuid(doc! {"userCommand": {}, "collectionUUID": 5}, "\"collectionUUID\" must be a UUID")]
#[case::uuid_text(doc! {"userCommand": {}, "collectionUUID": "x"}, "\"collectionUUID\" Invalid UUID string: x")]
fn errors_read_like_the_reference(#[case] document: Document, #[case] message: &str) {
    assert_eq!(error(document), message);
}

#[test]
fn the_first_error_follows_declaration_order_not_document_order() {
    assert_eq!(error(doc! {"indexes": 1, "userCommand": 2}), "\"userCommand\" must be a document");
}

#[test]
fn reads_values_defaults_and_raw_bson() {
    let id = bson::Uuid::new();
    let document = doc! {"userCommand": {"a": 1}, "indexes": [{"name": "n", "numPartitions": 2.0, "type": "vectorSearch"}], "collectionUUID": id, "raw": bson::oid::ObjectId::new()};
    let command: Command = from_document(&Context::root(), &document).unwrap();
    assert_eq!(command.user_command, doc! {"a": 1});
    assert_eq!(command.indexes, vec![Index { name: "n".into(), num_partitions: Some(2), kind: Some(Kind::VectorSearch) }]);
    assert_eq!(command.collection_uuid, id);
    assert!(matches!(command.raw, Some(Raw(Bson::ObjectId(_)))));
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename = "$bsonx::OneKey", rename_all = "camelCase")]
enum Score {
    Boost { value: f64 },
    Constant(i32),
}

#[derive(Debug, Deserialize, PartialEq)]
struct Operator {
    query: OneOrMore<String>,
    score: Option<Score>,
}

#[rstest::rstest]
#[case::empty(doc! {"query": []}, "\"query\" cannot be empty")]
#[case::single_type(doc! {"query": 5}, "\"query\" must be a string")]
#[case::element_type(doc! {"query": ["a", 5]}, "\"query[1]\" must be a string")]
#[case::no_variant(doc! {"query": "a", "score": {"other": 1}}, "\"score\" one of [boost, constant] must be present")]
#[case::two_variants(doc! {"query": "a", "score": {"boost": {"value": 1}, "constant": 1}}, "\"score\" only one of [boost, constant] may be present")]
#[case::in_variant(doc! {"query": "a", "score": {"boost": {}}}, "\"score.boost.value\" is required")]
fn one_or_more_and_keyed_enums_read_like_the_reference(#[case] document: Document, #[case] message: &str) {
    let error = from_document::<Operator>(&Context::root(), &document).unwrap_err();
    assert_eq!(error.to_string(), message);
}

#[test]
fn a_single_value_is_a_list_of_one_and_a_document_selects_an_enum_variant_by_key() {
    let document = doc! {"query": "a", "score": {"constant": 2}};
    let expected = Operator { query: OneOrMore(vec!["a".into()]), score: Some(Score::Constant(2)) };
    assert_eq!(from_document(&Context::root(), &document), Ok(expected));
}

#[rstest::rstest]
#[case(DEEPEST - 1, true)]
#[case(DEEPEST, false)]
#[case(1_000_000, false)]
fn a_command_is_not_nested_deeper_than_the_stack_allows(#[case] depth: usize, #[case] accepted: bool) {
    // Every level is a document in the field "" of the one around it.
    let length = |levels: usize| i32::try_from(5 + 7 * levels).unwrap().to_le_bytes();
    let opening = (1..=depth).rev().flat_map(|below| [&length(below)[..], &[3, 0]].concat());
    let bytes: Vec<u8> = opening.chain(length(0)).chain(std::iter::repeat_n(0, depth + 1)).collect();
    let run = move || decode(&bson::RawDocumentBuf::from_bytes(bytes).unwrap()).map(drop);
    let decoded = crate::on_command_stack(run);
    assert_eq!(decoded, if accepted { Ok(()) } else { Err("unknown error".to_owned()) });
}

#[test]
fn errors_are_reported_below_the_given_context() {
    let context = Context::root().child("userCommand");
    let error = from_document::<Index>(&context, &doc! {}).unwrap_err();
    assert_eq!(error.to_string(), "\"userCommand.name\" is required");
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Shape {
    Circle {
        radius: i32,
    },
    Point,
    #[serde(rename = "~oldPoint")]
    OldPoint,
}

#[derive(Debug, Deserialize, PartialEq)]
struct Drawing {
    #[serde(default)]
    shapes: Option<OneOrMany<Tagged<Shape>>>,
    #[serde(default)]
    fill: Option<DocumentOr<bool, Index>>,
}

#[rstest::rstest]
#[case::tag_missing(doc! {"shapes": {}}, "\"shapes.type\" is required")]
#[case::tag_type(doc! {"shapes": {"type": 1}}, "\"shapes.type\" must be a string")]
#[case::tag_unknown(doc! {"shapes": {"type": "x"}}, "\"shapes.type\" must be one of [circle, point]")]
#[case::not_tagged(doc! {"shapes": "point"}, "\"shapes\" must be a document")]
#[case::variant_field(doc! {"shapes": [{"type": "point"}, {"type": "circle"}]}, "\"shapes[1].radius\" is required")]
#[case::variant_unknown(doc! {"shapes": {"type": "circle", "radius": 1, "x": 1}}, "\"shapes\" unrecognized field \"x\". Expected fields are: radius, type")]
#[case::unit_unknown(doc! {"shapes": {"type": "point", "x": 1}}, "\"shapes\" unrecognized field \"x\". Expected fields are: type")]
#[case::neither(doc! {"fill": "yes"}, "\"fill\" must be a boolean or document")]
#[case::in_document(doc! {"fill": {}}, "\"fill.name\" is required")]
fn tagged_and_alternative_shapes_report_like_the_reference(#[case] document: Document, #[case] message: &str) {
    let error = from_document::<Drawing>(&Context::root(), &document).unwrap_err();
    assert_eq!(error.to_string(), message);
}

#[test]
fn reads_one_or_many_tagged_values_and_deprecated_names() {
    let one = doc! {"shapes": {"type": "oldPoint"}, "fill": true};
    let drawing: Drawing = from_document(&Context::root(), &one).unwrap();
    assert_eq!(drawing.shapes, Some(OneOrMany(vec![Tagged(Shape::OldPoint)])));
    assert_eq!(drawing.fill, Some(DocumentOr::Other(true)));
    let many = doc! {"shapes": [{"type": "circle", "radius": 2}, {"type": "point"}]};
    let drawing: Drawing = from_document(&Context::root(), &many).unwrap();
    let shapes = vec![Tagged(Shape::Circle { radius: 2 }), Tagged(Shape::Point)];
    assert_eq!(drawing.shapes, Some(OneOrMany(shapes)));
}

#[test]
fn a_document_is_encoded_alone_after_a_larger_one() {
    encode(&doc! {"text": "a longer document than the next one"}).unwrap();
    let small = doc! {"n": 1};
    assert_eq!(encode(&small).unwrap(), RawDocumentBuf::try_from(&small).unwrap());
}
