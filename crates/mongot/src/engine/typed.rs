//! Typed columns: the values of each document per path that are not analyzed text, and the
//! predicates over them (Lucene's point, doc values and keyword fields of mongot).

mod columns;
mod dense;
mod function;
mod geo;
mod haversine;
mod near;
mod numbers;
mod shape;
mod term;
mod tessellate;

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::ops::Bound;

use bson::{Binary, Bson, DateTime, spec::BinarySubtype};
use serde::{Deserialize, Serialize};

use super::mappings::FieldType;
use super::{Engine, FieldName};
use crate::{analysis, java};
pub use columns::{Column, Columns, Draft, Reader, Selected, double_key};
pub use dense::Checked;
pub use function::{Expression, NEAR, Near};
pub use geo::{GeoMapping, GeoPoint, Geometry, Kind, Region};
pub use near::Nearest;
pub use shape::{Relation, Triangle};
use term::{MAX_TERM_CHARS, java_prefix};

/// How a `number` field stores its values.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Representation {
    #[default]
    Double,
    Int64,
}

/// The options of a `number` mapping (`NumericFieldOptions`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NumberMapping {
    representation: Representation,
    index_integers: bool,
    index_doubles: bool,
}

impl Default for NumberMapping {
    fn default() -> Self {
        Self { representation: Representation::default(), index_integers: true, index_doubles: true }
    }
}

impl NumberMapping {
    /// Whether numbers are indexed as 64-bit integers, and not as doubles.
    pub fn is_int64(self) -> bool {
        self.representation == Representation::Int64
    }
}

impl FieldType {
    /// The column that holds the values a path has for this type. The types that only serve
    /// facets and `sortBetaV1` have columns of their own.
    pub fn column(&self, path: &str) -> String {
        match self {
            Self::StringFacet | Self::NumberFacet(_) | Self::DateFacet => format!("$facet:{path}"),
            Self::SortableStringBetaV1 | Self::SortableNumberBetaV1 | Self::SortableDateBetaV1 => format!("$beta:{path}"),
            _ => path.to_owned(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Normalizer {
    #[default]
    None,
    Lowercase,
}

/// The options of a `token` mapping.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TokenMapping {
    normalizer: Normalizer,
}

/// A value of a document at a path, or a value a query compares those with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    /// The path is in the document, whatever it holds.
    Present,
    Null,
    Boolean(bool),
    Long(i64),
    Double(f64),
    /// A NaN in a field of integers. It is 0 to queries, and the lowest integer to sorts and
    /// facets.
    NanInteger,
    /// Milliseconds since the epoch.
    Date(i64),
    ObjectId([u8; 12]),
    Uuid([u8; 16]),
    Token(String),
    /// A latitude and a longitude in degrees.
    Point(f64, f64),
    /// Every shape of a document at the path.
    Shape(Vec<Triangle>),
}

impl Value {
    /// The typed value of a BSON value, if it has one.
    pub fn of(value: &Bson) -> Option<Self> {
        match value {
            Bson::Null => Some(Self::Null),
            Bson::Boolean(value) => Some(Self::Boolean(*value)),
            Bson::Int32(value) => Some(Self::Long(i64::from(*value))),
            Bson::Int64(value) => Some(Self::Long(*value)),
            // A zero has no sign in an index.
            Bson::Double(value) => Some(Self::Double(value + 0.0)),
            Bson::DateTime(value) => Some(Self::Date(value.timestamp_millis())),
            Bson::ObjectId(value) => Some(Self::ObjectId(value.bytes())),
            Bson::String(value) => Some(Self::Token(value.clone())),
            Bson::Binary(value) => value.to_uuid().ok().map(|uuid| Self::Uuid(uuid.bytes())),
            _ => None,
        }
    }

    /// The name of the value's type in the reference's error texts (`Point.Type`).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Present | Self::Null => "NULL",
            Self::Boolean(_) => "BOOLEAN",
            Self::Long(_) | Self::Double(_) | Self::NanInteger => "NUMBER",
            Self::Date(_) => "DATE",
            Self::ObjectId(_) => "OBJECT_ID",
            Self::Uuid(_) => "UUID",
            Self::Token(_) => "STRING",
            Self::Point(..) | Self::Shape(_) => "GEO",
        }
    }

    /// How an indexed value compares with a query value of the same type. An indexed integer
    /// compares exactly with a double; an indexed double compares with an integer as a double
    /// (`RangeBoundToLongTransformer`, `RangeBoundToDoubleTransformer`).
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::as_conversions,
        reason = "Java's long and double casts"
    )]
    pub fn compare(&self, query: &Self) -> Option<Ordering> {
        match (self, query) {
            (Self::Null, Self::Null) => Some(Ordering::Equal),
            (Self::Boolean(a), Self::Boolean(b)) => Some(a.cmp(b)),
            (Self::Long(a), Self::Long(b)) | (Self::Date(a), Self::Date(b)) => Some(a.cmp(b)),
            (Self::Long(a), Self::Double(b)) => {
                let rounded = (*a as f64).partial_cmp(b)?;
                Some(rounded.then_with(|| i128::from(*a).cmp(&(*b as i128))))
            }
            (Self::Double(a), Self::Long(b)) => Some(a.total_cmp(&(*b as f64))),
            (Self::Double(a), Self::Double(b)) => Some(a.total_cmp(b)),
            (Self::ObjectId(a), Self::ObjectId(b)) => Some(a.cmp(b)),
            (Self::Uuid(a), Self::Uuid(b)) => Some(a.cmp(b)),
            (Self::Token(a), Self::Token(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    /// A number as an integer and as a double, each as a field of that representation holds it
    /// (`NumericPoint.getLongValueRepresentation`, `getDoubleValueRepresentation`).
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::as_conversions,
        reason = "Java's long and double casts"
    )]
    pub fn number(&self) -> Option<(i64, f64)> {
        match self {
            Self::Long(value) => Some((*value, *value as f64)),
            Self::Double(value) => Some((*value as i64, *value)),
            _ => None,
        }
    }

    /// The distance between two points.
    pub fn meters(&self, origin: &Self) -> Option<f64> {
        let (Self::Point(lat, lon), Self::Point(origin_lat, origin_lon)) = (self, origin) else {
            return None;
        };
        Some(haversine::meters(haversine::haversin_sort_key(*origin_lat, *origin_lon, *lat, *lon)))
    }

    /// What a field of type `kind` at `path` indexes for a value
    /// (`LuceneSearchIndexFieldValueHandler`). Keyword values are cut to what a Lucene term holds,
    /// as `IndexableFieldFactory` cuts them.
    pub(super) fn indexed(self, kind: &FieldType, path: &str, arity: Arity) -> Option<Self> {
        let number = self.number();
        match (kind, self) {
            (FieldType::NumberFacet(_) | FieldType::DateFacet, _) if arity == Arity::Multiple => None,
            (FieldType::NumberFacet(mapping), value) => value.indexed(&FieldType::Number(*mapping), path, arity),
            (FieldType::StringFacet | FieldType::DateFacet, Self::Null) => Some(Self::Null),
            (FieldType::StringFacet, Self::Token(text)) => {
                let room = MAX_TERM_CHARS.saturating_sub(1 + path.encode_utf16().count());
                Some(Self::Token(java_prefix(&text, room))).filter(|_| !text.is_empty())
            }
            (FieldType::SortableStringBetaV1, Self::Token(text)) => Some(Self::Token(java_prefix(&text, MAX_TERM_CHARS))),
            (FieldType::DateFacet | FieldType::SortableDateBetaV1, value @ Self::Date(_)) => Some(value),
            (FieldType::SortableNumberBetaV1, _) => number.map(|(_, double)| Self::Double(double)),
            (FieldType::StringFacet | FieldType::SortableStringBetaV1 | FieldType::DateFacet | FieldType::SortableDateBetaV1, _) => None,
            (_, Self::Null) => Some(Self::Null),
            (FieldType::Filter, value) => Some(value),
            (FieldType::Boolean, value @ Self::Boolean(_))
            | (FieldType::Date, value @ Self::Date(_))
            | (FieldType::ObjectId, value @ Self::ObjectId(_))
            | (FieldType::Uuid, value @ Self::Uuid(_)) => Some(value),
            (FieldType::Token(token), Self::Token(text)) => Some(Self::Token(token.normalize(&java_prefix(&text, MAX_TERM_CHARS)))),
            (FieldType::Number(mapping), Self::Long(_)) if !mapping.index_integers => None,
            (FieldType::Number(mapping), Self::Double(_)) if !mapping.index_doubles => None,
            (FieldType::Number(mapping), _) => number.map(|(long, double)| match mapping.representation {
                Representation::Int64 if double.is_nan() => Self::NanInteger,
                Representation::Int64 => Self::Long(long),
                Representation::Double => Self::Double(double),
            }),
            _ => None,
        }
    }
}

impl Value {
    /// The value that sorts and facets see.
    pub(super) fn for_sorting(self) -> Self {
        if self == Self::NanInteger { Self::Long(i64::MIN) } else { self }
    }
}

impl From<&Value> for Bson {
    /// The value as replies show it. What has no BSON form is null.
    fn from(value: &Value) -> Self {
        match value {
            Value::Boolean(value) => Self::Boolean(*value),
            Value::Long(value) => Self::Int64(*value),
            Value::Double(value) => Self::Double(*value),
            Value::Date(value) => Self::DateTime(DateTime::from_millis(*value)),
            Value::ObjectId(value) => Self::ObjectId((*value).into()),
            Value::Uuid(value) => Self::Binary(Binary { subtype: BinarySubtype::Uuid, bytes: value.to_vec() }),
            Value::Token(value) => Self::String(value.clone()),
            Value::Present | Value::Null | Value::NanInteger | Value::Point(..) | Value::Shape(_) => Self::Null,
        }
    }
}

/// MQL's order of values: by type bracket (`SortUtil.java:62`), then by value.
pub fn mql_order(a: &Value, b: &Value) -> Ordering {
    let bracket = |value: &Value| match value {
        Value::Present | Value::Null => 10,
        Value::Long(_) | Value::Double(_) | Value::NanInteger => 30,
        Value::Token(_) => 60,
        Value::Uuid(_) => 90,
        Value::ObjectId(_) => 100,
        Value::Boolean(_) => 110,
        Value::Date(_) => 120,
        Value::Point(..) | Value::Shape(_) => 255,
    };
    match (a, b) {
        (Value::Long(a), Value::Long(b)) => a.cmp(b),
        _ => match (a.number(), b.number()) {
            // A NaN is the lowest number.
            (Some((_, a)), Some((_, b))) => b.is_nan().cmp(&a.is_nan()).then_with(|| a.total_cmp(&b)),
            _ => bracket(a).cmp(&bracket(b)).then_with(|| a.compare(b).unwrap_or(Ordering::Equal)),
        },
    }
}

impl TokenMapping {
    fn normalize(&self, text: &str) -> String {
        match self.normalizer {
            Normalizer::None => text.to_owned(),
            Normalizer::Lowercase => analysis::lowercase(text),
        }
    }
}

/// Whether a value is the one value of its path, or sits in an array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arity {
    Single,
    Multiple,
}

/// What a typed query asks of the values of a path.
#[derive(Debug, Clone, PartialEq)]
pub enum Predicate {
    Range(Bound<Value>, Bound<Value>),
    /// Equal to one of the values. A number is compared in the representation of the field
    /// (`InQueryFactory.numericQuery`).
    In(Vec<Value>),
    /// A single number or date, scored by its distance to an origin: a distance of the pivot
    /// scores half (`LongDistanceFeatureQuery`, `NumericNearQueryFactory`).
    Near(Value, f64),
    /// A point in a region.
    Within(Region),
    /// A shape that relates to a geometry.
    Relates(Relation, Box<::geo::GeometryCollection>),
}

impl Predicate {
    /// Whether a geo value satisfies the predicate.
    pub(super) fn holds(&self, value: &Value) -> bool {
        match (self, value) {
            (Self::Within(region), Value::Point(lat, lon)) => region.contains(*lat, *lon),
            (Self::Relates(relation, query), Value::Shape(shape)) => relation.holds(shape, query),
            _ => false,
        }
    }
}

/// The Lucene type of the terms of a value, if it has terms.
pub(super) fn term_type(value: &Value) -> Option<&'static str> {
    match value {
        Value::Null => Some("null"),
        Value::Boolean(_) => Some("boolean"),
        Value::ObjectId(_) => Some("objectId"),
        Value::Uuid(_) => Some("uuid"),
        Value::Token(_) => Some("token"),
        _ => None,
    }
}

/// Whether an indexed value is on the `side` of a bound that the range covers.
pub(super) fn within(value: &Value, bound: &Bound<Value>, side: Ordering) -> bool {
    match bound {
        Bound::Unbounded => true,
        Bound::Included(bound) => value.compare(bound).is_some_and(|order| order == side || order.is_eq()),
        Bound::Excluded(bound) => value.compare(bound) == Some(side),
    }
}

/// `pivot / (pivot + distance)`: in meters for points, on whole numbers for single integers and
/// dates, on doubles for single doubles. An integer field has no pivot below one.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Java's long to double cast")]
pub(super) fn nearness(arity: Arity, value: &Value, origin: &Value, pivot: f64) -> Option<f64> {
    const MAX: f64 = i64::MAX as f64;
    let distance = match (value, origin, origin.number()) {
        (Value::Point(..), Value::Point(..), _) => return value.meters(origin).map(|meters| pivot / (pivot + meters)),
        _ if arity == Arity::Multiple => return None,
        (Value::Date(value), Value::Date(origin), _) => value.abs_diff(*origin),
        (Value::Long(value), _, Some((long, double))) if (1.0..=MAX).contains(&pivot) && (double.abs() <= MAX || double.is_nan()) => {
            value.abs_diff(long)
        }
        (Value::Double(value), _, Some((_, double))) => {
            let near = pivot / (pivot + (double - value).abs());
            return Some(if near.is_nan() { 0.0 } else { near });
        }
        _ => return None,
    };
    let pivot = pivot.trunc();
    Some(pivot / (pivot + distance.min(i64::MAX.unsigned_abs()) as f64))
}

impl Engine {
    /// The paths that a wildcard can stand for, those with terms of any type, in the order of the
    /// reference: it takes them from the `HashSet` of the names of every indexed Lucene field
    /// (`LucenePath.getPathsInLucene`, `FieldInfos.getIndexedFields`).
    pub fn term_paths(&self) -> Vec<&str> {
        let is_token = |path: &str| {
            self.definition.types(path).iter().any(|kind| matches!(kind, FieldType::Token(_) | FieldType::SortableStringBetaV1))
        };
        let typed = self.parts.iter().flat_map(|part| part.segment.typed.term_paths());
        let typed = typed.filter(|(path, value)| !matches!(value, Value::Token(_)) || is_token(path));
        let typed =
            typed.filter_map(|(path, value)| Some((self.lucene_name(path, format!("$type:{}/{path}", term_type(value)?)), Some(path))));
        let shown = |field: &FieldName| field.multi.is_none() || *field == FieldName::autocomplete(&field.path);
        let texts = self.fields().map(|field| (self.lucene_field(field), shown(field).then_some(&*field.path)));
        let embedded = self.has_embedded().then_some(["$meta/embeddedRoot", "$meta/embeddedPath"]).into_iter().flatten();
        let facets = self.definition.has_string_facets().then_some("$facets");
        let meta = ["$meta/_id", "$meta/fieldNames"].into_iter().chain(embedded).chain(facets).map(|name| (name.to_owned(), None));
        let names: BTreeMap<String, Option<&str>> = texts.chain(typed).chain(meta).collect();
        let mut names: Vec<(String, Option<&str>)> = names.into_iter().collect();
        let size = names.len();
        names.sort_by_key(|(name, _)| java::hash_slot(name, size));
        let mut seen = HashSet::new();
        names.into_iter().filter_map(|(_, path)| path).filter(|path| seen.insert(*path)).collect()
    }

    /// Whether `path` is a `geo` field, and one that indexes shapes if `shapes` are asked for.
    pub fn is_geo(&self, path: &str, shapes: bool) -> bool {
        let geo = |kind: &FieldType| matches!(kind, FieldType::Geo(geo) if geo.index_shapes || !shapes);
        self.definition.types(path).iter().any(geo)
    }

    /// Whether `path` is indexed for comparisons with `value`, or at all when there is none.
    pub fn is_filterable(&self, path: &str, value: Option<&Value>) -> bool {
        self.definition.types(path).iter().any(|kind| value.is_none_or(|value| value.clone().indexed(kind, path, Arity::Single).is_some()))
    }

    /// A query value as `path` indexes it: a string becomes the one term of the token field. A
    /// path that is not a token field has no such terms, and its analyzer must still give one
    /// (`AnalyzedText.applyTokenFieldTypeNormalizer`).
    pub fn normalized(&self, path: &str, value: &Value) -> Result<Value, String> {
        let Value::Token(text) = value else {
            return Ok(value.clone());
        };
        let token = self.definition.types(path).iter().find_map(|kind| match kind {
            FieldType::Token(token) => Some(vec![token.normalize(text)]),
            FieldType::Filter => Some(vec![text.clone()]),
            _ => None,
        });
        let analyzed = || self.definition.search_analyzer(None).analyze(text).into_iter().map(|token| token.term).collect();
        match token.unwrap_or_else(analyzed).as_slice() {
            [term] => Ok(Value::Token(term.clone())),
            _ => Err(format!("Path '{path}' needs to be indexed as token")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Checked against the reference: a null is indexed for a facet field, but an array of a
    // number or date facet is not indexed at all.
    #[rstest::rstest]
    #[case::a_string_facet(FieldType::StringFacet, Arity::Single, Some(Value::Null))]
    #[case::a_string_facet_array(FieldType::StringFacet, Arity::Multiple, Some(Value::Null))]
    #[case::a_number_facet(FieldType::NumberFacet(NumberMapping::default()), Arity::Single, Some(Value::Null))]
    #[case::a_number_facet_array(FieldType::NumberFacet(NumberMapping::default()), Arity::Multiple, None)]
    #[case::a_date_facet(FieldType::DateFacet, Arity::Single, Some(Value::Null))]
    fn a_null_is_indexed_for_a_facet_field_outside_arrays_of_numbers_and_dates(
        #[case] kind: FieldType,
        #[case] arity: Arity,
        #[case] expected: Option<Value>,
    ) {
        assert_eq!(Value::Null.indexed(&kind, "t", arity), expected);
    }

    #[test]
    fn the_null_of_a_facet_field_is_a_null_of_its_path() {
        let definition = bson::doc! {"mappings": {"dynamic": false, "fields": {"t": {"type": "stringFacet"}}}};
        let mut engine = Engine::new("default", &definition);
        let read = engine.read(&[&bson::doc! {"_id": 1, "t": null}], |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        let values: Vec<Value> = engine.column("t", false).map(|(_, value)| value.into_owned()).collect();
        assert_eq!((values, engine.column("$facet:t", false).count()), (vec![Value::Null], 0));
    }
}
