//! The values typed operators take: a field path, a value of any indexed type, a range or
//! `near` point.

use bson::Bson;
use serde::Deserialize;

use super::Paths;
use super::options::{Path, Score};
use crate::bsonx::Raw;
use crate::engine::{FieldName, GeoPoint, Value};

/// A path that names a field, not one of its `multi` variants (`Operators.fieldPathFromBson`).
#[derive(Debug, Deserialize)]
#[serde(try_from = "Path")]
pub struct FieldPath(pub String);

impl TryFrom<Path> for FieldPath {
    type Error = &'static str;

    fn try_from(path: Path) -> Result<Self, Self::Error> {
        match path {
            Path::Field(FieldName { path, multi: None }) => Ok(Self(path.to_string())),
            Path::Field(_) | Path::Wildcard(_) => Err("multi field not permitted for this operator"),
        }
    }
}

/// The paths an operator on `paths` and its score option read
/// (`Operators.getAdjacentChildPaths`).
pub fn field_paths(paths: &[FieldPath], score: Option<&Score>) -> Paths {
    Paths::new(paths.iter().map(|FieldPath(path)| path.clone()), score)
}

/// A value of any type an index holds, `null` included (`Value.fromBson`).
#[derive(Debug, Deserialize)]
#[serde(try_from = "Raw")]
pub struct Operand(pub Value);

impl TryFrom<Raw> for Operand {
    type Error = &'static str;

    fn try_from(Raw(value): Raw) -> Result<Self, Self::Error> {
        match (Value::of(&value), value) {
            (Some(value), _) => Ok(Self(value)),
            (None, Bson::Binary(_)) => Err("binary value must be UUID subtype 4"),
            (None, _) => Err("must be a boolean, objectId, number, string, date, uuid, or null"),
        }
    }
}

/// A bound or an origin (`Point.fromBson`).
#[derive(Debug, Deserialize)]
#[serde(rename = "$bsonx::ByType")]
pub enum Point {
    #[serde(rename = "document")]
    Geo(GeoPoint),
    #[serde(rename = "other")]
    Value(Scalar),
}

/// A point that is not a GeoJSON point.
#[derive(Debug, Deserialize)]
#[serde(try_from = "Raw")]
pub struct Scalar(pub Value);

impl TryFrom<Raw> for Scalar {
    type Error = String;

    fn try_from(Raw(value): Raw) -> Result<Self, Self::Error> {
        match (Value::of(&value), value) {
            (Some(value), _) => Ok(Self(value)),
            (None, Bson::Binary(_)) => Err("must be a UUID".to_owned()),
            (None, other) => Err(format!("Type is not supported: {}", crate::java::bson_type(&other))),
        }
    }
}

#[cfg(test)]
mod tests {
    use bson::oid::ObjectId;
    use bson::{DateTime, Document, Uuid, doc};

    use crate::bsonx::Context;
    use crate::engine::Engine;
    use crate::query::parse_operator;

    fn oid(last: u8) -> ObjectId {
        ObjectId::from_bytes([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, last])
    }

    fn uuid(last: u8) -> Uuid {
        Uuid::from_bytes([0, 0, 0, 0, 0, 0, 0x40, 0, 0x80, 0, 0, 0, 0, 0, 0, last])
    }

    fn date(millis: i64) -> DateTime {
        DateTime::from_millis(millis)
    }

    const DAY: i64 = 86_400_000;

    fn typed() -> Engine {
        let fields = doc! {
            "tag": {"type": "token"}, "tagl": {"type": "token", "normalizer": "lowercase"},
            "n64": {"type": "number", "representation": "int64"},
            "nd": {"type": "number", "indexIntegers": false}, "ni": {"type": "number", "indexDoubles": false},
        };
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true, "fields": fields}});
        let documents = [
            doc! {"_id": 1, "n": 1, "n64": 1, "nd": 1, "ni": 1, "s": "alpha", "tag": "Red", "tagl": "Red", "b": true, "d": date(0), "o": oid(1), "u": uuid(1)},
            doc! {"_id": 2, "n": 2_i64, "n64": 2.7, "nd": 1.0, "ni": 1.0, "s": "beta", "tag": "red", "tagl": "red", "b": false, "d": date(10 * DAY), "o": oid(2), "u": uuid(2)},
            doc! {"_id": 3, "n": 2.5, "n64": -3, "s": "gamma delta", "tag": "Blue", "tagl": "Blue", "b": true, "d": date(20 * DAY), "o": oid(3), "u": uuid(3), "nul": null},
            doc! {"_id": 4, "n": [10, 20], "tag": ["red", "green"], "tagl": ["red", "green"], "b": [true, false], "arr": []},
            doc! {"_id": 5, "n": -1500.0, "nested": {"x": 1, "y": "deep"}, "nul": null},
            doc! {"_id": 6, "n": 0, "s": "", "emptyDoc": {}},
            doc! {"_id": 7, "n": "3"},
            doc! {"_id": 8},
        ];
        documents.iter().for_each(|document| engine.upsert(document));
        engine
    }

    /// The `_id` and score of each match, or the error text.
    fn run(query: Document) -> Result<Vec<(i32, f32)>, String> {
        let engine = typed();
        let operator = parse_operator(&Context::root(), &query).map_err(|e| e.to_string())?;
        let hits = operator.query(&engine)?.run(&engine);
        Ok(hits.iter().filter_map(|(doc, score)| Some((engine.id_of(*doc)?.as_i32()?, *score))).collect())
    }

    #[rstest::rstest]
    #[case(doc! {"equals": {"path": "b", "value": true, "score": {"boost": {"value": 3}}}}, &[(1, 3.0), (3, 3.0), (4, 3.0)])]
    #[case(doc! {"equals": {"path": "o", "value": oid(1)}}, &[(1, 1.0)])]
    #[case(doc! {"equals": {"path": "u", "value": uuid(2)}}, &[(2, 1.0)])]
    #[case(doc! {"equals": {"path": "d", "value": date(0)}}, &[(1, 1.0)])]
    #[case(doc! {"equals": {"path": "n", "value": 2}}, &[(2, 1.0)])]
    #[case(doc! {"equals": {"path": "n", "value": 20_i64}}, &[(4, 1.0)])]
    #[case(doc! {"equals": {"path": "n", "value": 3}}, &[])]
    #[case(doc! {"equals": {"path": "n64", "value": 2}}, &[(2, 1.0)])]
    #[case(doc! {"equals": {"path": "nd", "value": 1}}, &[(2, 1.0)])]
    #[case(doc! {"equals": {"path": "ni", "value": 1}}, &[(1, 1.0)])]
    #[case(doc! {"equals": {"path": "nul", "value": null}}, &[(3, 1.0), (5, 1.0)])]
    #[case(doc! {"equals": {"path": "tag", "value": "red"}}, &[(2, 1.0), (4, 1.0)])]
    #[case(doc! {"equals": {"path": "tagl", "value": "RED"}}, &[(1, 1.0), (2, 1.0), (4, 1.0)])]
    #[case(doc! {"equals": {"path": "s", "value": "alpha"}}, &[])]
    #[case(doc! {"in": {"path": "n", "value": [1, 2.5]}}, &[(1, 1.0), (3, 1.0)])]
    #[case(doc! {"in": {"path": "n64", "value": 2.5}}, &[(2, 1.0)])]
    #[case(doc! {"in": {"path": ["nd", "ni"], "value": [1]}}, &[(1, 1.0), (2, 1.0)])]
    #[case(doc! {"in": {"path": "tag", "value": ["red", "Blue"]}}, &[(2, 1.0), (3, 1.0), (4, 1.0)])]
    #[case(doc! {"range": {"path": "n", "gte": 1, "lte": 2.5}}, &[(1, 1.0), (2, 1.0), (3, 1.0)])]
    #[case(doc! {"range": {"path": "n", "gt": 15}}, &[(4, 1.0)])]
    #[case(doc! {"range": {"path": "n", "gt": 1, "lt": null}}, &[(2, 1.0), (3, 1.0), (4, 1.0)])]
    #[case(doc! {"range": {"path": "n64", "gt": 2}}, &[])]
    #[case(doc! {"range": {"path": ["n", "n64"], "gte": -5, "lte": 2}}, &[(1, 2.0), (2, 2.0), (3, 1.0), (6, 1.0)])]
    #[case(doc! {"range": {"path": "d", "lt": date(10 * DAY)}}, &[(1, 1.0)])]
    #[case(doc! {"range": {"path": "o", "gte": oid(1), "lt": oid(3)}}, &[(1, 1.0), (2, 1.0)])]
    #[case(doc! {"range": {"path": "u", "gte": uuid(2)}}, &[(2, 1.0), (3, 1.0)])]
    #[case(doc! {"range": {"path": "tag", "gte": "a", "lt": "s"}}, &[(2, 1.0), (4, 1.0)])]
    #[case(doc! {"exists": {"path": "n"}}, &[(1, 1.0), (2, 1.0), (3, 1.0), (4, 1.0), (5, 1.0), (6, 1.0), (7, 1.0)])]
    #[case(doc! {"exists": {"path": "arr"}}, &[(4, 1.0)])]
    #[case(doc! {"exists": {"path": "emptyDoc"}}, &[(6, 1.0)])]
    #[case(doc! {"exists": {"path": "nested.x"}}, &[(5, 1.0)])]
    #[case(doc! {"near": {"path": "n", "origin": 2, "pivot": 2}}, &[(1, 0.6666667), (2, 1.0), (3, 0.8), (5, 0.0013297872), (6, 0.5)])]
    #[case(doc! {"near": {"path": "n64", "origin": 1, "pivot": 0.5}}, &[])]
    #[case(doc! {"near": {"path": "n64", "origin": 1, "pivot": 1}}, &[(1, 1.0), (2, 0.5), (3, 0.2)])]
    #[case(doc! {"near": {"path": "d", "origin": date(10 * DAY), "pivot": DAY}}, &[(1, 0.09090909), (2, 1.0), (3, 0.09090909)])]
    #[case(doc! {"exists": {"path": "d", "score": {"constant": {"value": 0}}}}, &[(1, 0.0), (2, 0.0), (3, 0.0)])]
    #[case(doc! {"exists": {"path": "d", "score": {"boost": {"path": "n"}}}}, &[(1, 1.0), (2, 2.0), (3, 2.5)])]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"path": {"value": "year", "undefined": 7}}}}}, &[(1, 7.0), (2, 7.0), (3, 7.0)])]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"add": [{"constant": 1}, {"path": "n"}]}}}}, &[(1, 2.0), (2, 3.0), (3, 3.5)])]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"multiply": [{"score": "relevance"}, {"log1p": {"constant": 9}}]}}}}, &[(1, 1.0), (2, 1.0), (3, 1.0)])]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"gauss": {"path": "n", "origin": 2, "scale": 1}}}}}, &[(1, 0.5), (2, 1.0), (3, 0.8408964)])]
    fn typed_operators_match_and_score(#[case] query: Document, #[case] hits: &[(i32, f32)]) {
        assert_eq!(run(query), Ok(hits.to_vec()));
    }

    #[rstest::rstest]
    #[case(doc! {"equals": {"path": "s", "value": "gamma delta"}}, "Path 's' needs to be indexed as token")]
    #[case(doc! {"equals": {"path": "a"}}, "\"equals.value\" is required")]
    #[case(doc! {"equals": {}}, "\"equals.path\" is required")]
    #[case(doc! {"equals": {"path": ["a", "b"], "value": false}}, "\"equals.path\" must be a string")]
    #[case(doc! {"equals": {"path": "a", "value": [1]}}, "\"equals.value\" must be a boolean, objectId, number, string, date, uuid, or null")]
    #[case(doc! {"equals": {"path": "a", "value": bson::Binary { subtype: bson::spec::BinarySubtype::Generic, bytes: vec![1] }}}, "\"equals.value\" binary value must be UUID subtype 4")]
    #[case(doc! {"equals": {"path": "b", "value": true, "query": "x"}}, "\"equals\" unrecognized field \"query\". Expected fields are: doesNotAffect, path, score, value")]
    #[case(doc! {"in": {"path": "a", "value": [1, true, 3]}}, "\"in.value\" must have elements of the same type")]
    #[case(doc! {"in": {"path": "a", "value": null}}, "\"in.value\" value type cannot be null")]
    #[case(doc! {"in": {"path": "a", "value": [1, null, 3]}}, "\"in.value[1]\" value type cannot be null")]
    #[case(doc! {"in": {"path": "a", "value": []}}, "\"in.value\" cannot be empty")]
    #[case(doc! {"in": {"path": "a"}}, "\"in.value\" is required")]
    #[case(doc! {"in": {"path": {"value": "s", "multi": "m"}, "value": ["x"]}}, "\"in.path\" multi field not permitted for this operator")]
    #[case(doc! {"range": {"path": "n"}}, "\"range\" must specify at least one of [lt, lte, gt, gte]")]
    #[case(doc! {"range": {"path": "n", "gt": 1, "gte": 1, "lt": 2, "lte": 2}}, "\"range\" at most one of [gt, gte] may be present")]
    #[case(doc! {"range": {"path": "n", "lt": 13.0, "lte": 14.0}}, "\"range\" at most one of [lt, lte] may be present")]
    #[case(doc! {"range": {"path": "n", "lt": 13.0, "gt": 14.0}}, "\"range\" gt/gte must not be greater than lt/lte")]
    #[case(doc! {"range": {"path": "n", "gte": 13.0, "lt": 13.0}}, "\"range\" bounds must both be inclusive if they are equal")]
    #[case(doc! {"range": {"path": "n", "gt": 1, "lt": date(0)}}, "\"range\" bounds must be of the same type")]
    #[case(doc! {"range": {"path": "b", "lt": true}}, "\"range\" range operator does not support BOOLEAN point type")]
    #[case(doc! {"range": {"path": "n", "lt": {"type": "Point", "coordinates": [10.0, 12.0]}}}, "\"range\" range operator does not support GEO point type")]
    #[case(doc! {"range": {"path": "n", "lt": [1]}}, "\"range.lt\" Type is not supported: ARRAY")]
    #[case(doc! {"range": {"gte": 1}}, "\"range.path\" is required")]
    #[case(doc! {"near": {"path": "n", "origin": 1, "pivot": 0}}, "\"near.pivot\" must be positive")]
    #[case(doc! {"near": {"path": "n", "pivot": 13}}, "\"near.origin\" is required")]
    #[case(doc! {"near": {"path": "o", "origin": oid(1), "pivot": 5}}, "\"near.origin\" Unsupported type: OBJECT_ID")]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"path": "tag"}}}}, "path expression for function score requires path \"tag\" to be indexed as numeric")]
    #[case(doc! {"exists": {"path": "d", "score": {"boost": {"value": 2}, "constant": {"value": 1}}}}, "\"exists.score\" only one of [boost, constant, function] may be present")]
    #[case(doc! {"exists": {"path": "d", "score": {"embedded": {"aggregate": "sum"}}}}, "\"exists.score\" one of [boost, constant, function] must be present")]
    #[case(doc! {"exists": {"path": "d", "score": {"boost": {"value": 2}, "extra": 1}}}, "\"exists.score\" unrecognized field \"extra\". Expected fields are: boost, constant, function")]
    #[case(doc! {"exists": {"path": "d", "score": {"boost": {}}}}, "\"exists.score.boost\" one of [value, path] must be present")]
    #[case(doc! {"exists": {"path": "d", "score": {"boost": {"value": 2, "path": "n"}}}}, "\"exists.score.boost\" only one of [value, path] may be present")]
    #[case(doc! {"exists": {"path": "d", "score": {"boost": {"value": 2, "undefined": 1}}}}, "\"exists.score.boost\" \"undefined\" cannot be present when \"value\" is present")]
    #[case(doc! {"exists": {"path": "d", "score": {"boost": {"value": 0}}}}, "\"exists.score.boost.value\" must be positive")]
    #[case(doc! {"exists": {"path": "d", "score": {"constant": {"value": -1}}}}, "\"exists.score.constant.value\" cannot be negative")]
    #[case(doc! {"exists": {"path": "d", "score": {"constant": {}}}}, "\"exists.score.constant.value\" is required")]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {}}}}, "\"exists.score.function\" one of [add, constant, gauss, log, log1p, multiply, path, score] must be present")]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"add": [{"constant": 1}]}}}}, "\"exists.score.function.add\" add expression must have at least two arguments")]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"score": "x"}}}}, "\"exists.score.function.score\" score field must have value \"relevance\"")]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"gauss": {"path": "n", "origin": 0, "scale": 0}}}}}, "\"exists.score.function.gauss.scale\" must be nonzero")]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"gauss": {"path": "n", "origin": 0, "scale": 1, "decay": 1}}}}}, "\"exists.score.function.gauss.decay\" must be between 0 and 1 (exclusive)")]
    #[case(doc! {"exists": {"path": "d", "score": {"function": {"gauss": {"path": "n", "scale": 1}}}}}, "\"exists.score.function.gauss.origin\" is required")]
    fn invalid_typed_queries_are_rejected_with_the_reference_text(#[case] query: Document, #[case] error: &str) {
        assert_eq!(run(query), Err(error.to_owned()));
    }

    #[rstest::rstest]
    #[case(doc! {"embeddedDocument": {"path": "items", "operator": {"range": {"path": "items.n", "gte": 10}}}}, &[2])]
    #[case(doc! {"embeddedDocument": {"path": "items", "operator": {"compound": {"must": [{"equals": {"path": "items.n", "value": 5}}, {"equals": {"path": "items.ok", "value": true}}]}}}}, &[1])]
    #[case(doc! {"embeddedDocument": {"path": "items", "operator": {"near": {"path": "items.n", "origin": 5, "pivot": 1}}}}, &[1, 2])]
    #[case(doc! {"exists": {"path": "items.n"}}, &[])]
    #[case(doc! {"exists": {"path": "items"}}, &[1, 2])]
    #[case(doc! {"exists": {"path": "name"}}, &[1])]
    fn typed_values_belong_to_the_embedded_document_they_are_in(#[case] query: Document, #[case] ids: &[i32]) {
        let fields = doc! {"items": {"type": "embeddedDocuments", "dynamic": true}, "name": {"type": "autocomplete"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        engine.upsert(&doc! {"_id": 1, "name": "first", "items": [{"n": 5, "ok": true}, {"n": 7, "ok": false}]});
        engine.upsert(&doc! {"_id": 2, "items": [{"n": 5, "ok": false}, {"n": 50, "ok": true}]});
        let operator = parse_operator(&Context::root(), &query).unwrap();
        let hits = operator.query(&engine).unwrap().run(&engine);
        let found: Vec<i32> = hits.iter().filter_map(|(doc, _)| engine.id_of(*doc)?.as_i32()).collect();
        assert_eq!(found, ids);
    }
}
