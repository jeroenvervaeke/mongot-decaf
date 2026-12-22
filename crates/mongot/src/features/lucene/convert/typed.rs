//! The Lucene queries of typed values: ranges, sets and distances over points and keywords.

use std::ops::Bound;

use bson::{Bson, DateTime, doc};

use super::{Converter, interval, multi_term, should};

use crate::engine::{Expression, FieldType, Label, Near, Occur, OrElse, Predicate, Query, Value};
use crate::java;

/// A numeric Lucene field type: for single values, for values in arrays, and the one that
/// `numericV2Semantics` uses for both.
#[derive(Clone, Copy)]
struct PointType {
    names: [&'static str; 3],
    representation: Option<&'static str>,
}

type Bounds<'b> = (&'b Bound<Value>, &'b Bound<Value>);

const DATE: PointType = PointType { names: ["date", "dateMultiple", "dateV2"], representation: None };
const INT64: PointType = PointType { names: ["int64", "int64Multiple", "int64V2"], representation: Some("int64") };
const DOUBLE: PointType = PointType { names: ["double", "doubleMultiple", "doubleV2"], representation: Some("double") };

impl PointType {
    /// The number a value is indexed as, if fields of this type index it.
    fn encode(self, value: &Value) -> Option<i64> {
        match (self.representation, value) {
            (None, Value::Date(value)) | (Some("int64"), Value::Long(value)) => Some(*value),
            (Some("double"), Value::Double(value)) => Some(encode(*value)),
            _ => None,
        }
    }
}

impl Converter<'_> {
    pub(super) fn typed(&self, path: &str, predicate: &Predicate, query: &Query) -> Query {
        match predicate {
            Predicate::Range(lower, upper) => self.range(path, (lower, upper), query),
            Predicate::In(_) => self.in_values(query).unwrap_or_else(|| Query::no_docs("")),
            Predicate::Near(Value::Point(lat, lon), pivot) => {
                let [lat, lon, pivot] = [lat, lon, pivot].map(|number| java::number(*number));
                let class = "LatLonPointDistanceFeatureQuery";
                query.clone().leaf(class, None, format!("{class}(field=,originLat={lat},originLon={lon},pivotDistance={pivot})"))
            }
            Predicate::Near(origin, pivot) => self.near(path, origin, *pivot, query),
            Predicate::Within(region) => self.within(path, region, query),
            Predicate::Relates(relation, shapes) => self.relates(path, *relation, &shapes.0, query),
        }
    }

    /// `RangeQueryFactory`.
    fn range(&self, path: &str, (lower, upper): Bounds<'_>, query: &Query) -> Query {
        let ((Bound::Included(value) | Bound::Excluded(value), _) | (_, Bound::Included(value) | Bound::Excluded(value))) = (lower, upper)
        else {
            return Query::no_docs("");
        };
        match value {
            Value::Date(_) => self.points(DATE, path, (lower, upper), query),
            Value::Long(_) | Value::Double(_) => {
                should([INT64, DOUBLE].map(|kind| self.points(kind, path, (lower, upper), query)).to_vec()).constant()
            }
            _ => {
                let (kind, _) = keyword_term(value);
                let text = term_range((lower, upper), java::term);
                let shown = if kind == "objectId" { term_range((lower, upper), hex) } else { text.clone() };
                let args = doc! {"path": path, "value": interval(&shown)};
                let index = multi_term("TermRangeQuery", Some(args), format!("{}:{text}", self.typed_field(kind, path)), query);
                self.or_doc_values(index, kind, path, (lower, upper), query)
            }
        }
    }

    /// `EqualsQueryFactory`.
    pub(super) fn equals(&self, path: &str, value: &Value, query: &Query) -> Query {
        let bound = Bound::Included(value.clone());
        let (kind, term) = keyword_term(value);
        let index = || self.keyword(kind, path, &term, query).constant();
        match value {
            Value::Date(_) | Value::Long(_) | Value::Double(_) => self.range(path, (&bound, &bound), query),
            Value::Uuid(_) | Value::Token(_) => self.or_doc_values(index(), kind, path, (&bound, &bound), query),
            _ => index(),
        }
    }

    /// A query on the terms of a keyword field, next to one on its doc values.
    fn or_doc_values(&self, index: Query, kind: &str, path: &str, bounds: Bounds<'_>, query: &Query) -> Query {
        let values = format!("{}:{}", self.typed_field(kind, path), term_range(bounds, java::bytes));
        let values = query.clone().leaf("SortedSetDocValuesRangeQuery", Some(doc! {}), values);
        index.labeled(Label::OrElse(OrElse::DocValues, Box::new(values)))
    }

    /// `NumericRangeQueryFactory` and `DateRangeQueryFactory` for one field type.
    fn points(&self, kind: PointType, path: &str, (lower, upper): Bounds<'_>, query: &Query) -> Query {
        let Some((from, to)) = inclusive(kind, lower, upper) else {
            return Query::no_docs("bounds are outside representable range");
        };
        // The reference reads the flag only for bounds with a value of the type between them.
        let newer = self.flag("numericV2Semantics", false);
        let [single, multiple, both] = kind.names;
        let by_index_or_values = |name: &'static str, arities: &[bool]| {
            let index = self.point_range(kind, name, arities, path, (from, to), query);
            let range = format!("{}:[{from} TO {to}]", self.typed_field(name, path));
            let values = query.clone().leaf("SortedNumericDocValuesRangeQuery", Some(doc! {}), range);
            index.labeled(Label::OrElse(OrElse::DocValues, Box::new(values)))
        };
        let legacy = || {
            should(vec![by_index_or_values(single, &[false]), self.point_range(kind, multiple, &[true], path, (from, to), query)])
                .constant()
        };
        if !newer {
            return legacy();
        }
        let by_sort = self.flag("indexSortRangeQueryOptimizationEnabled", false);
        match self.definition.get_document("sort") {
            Ok(_) if by_sort => {
                let text = format!("{}:[{from} TO {to}]", self.typed_field(both, path));
                let sorted = query.clone().leaf("IndexSortSortedNumericDocValuesRangeQuery", Some(doc! {"path": path}), text);
                sorted.labeled(Label::OrElse(OrElse::IndexSort, Box::new(by_index_or_values(both, &[false, true]))))
            }
            _ if kind.representation.is_none() => by_index_or_values(both, &[false, true]),
            _ => legacy(),
        }
    }

    /// `LongPoint.newRangeQuery`, with what `PointRangeQuery.rewrite` makes of it for the values
    /// that the field has. `arities` says whether the field holds values from arrays.
    fn point_range(&self, kind: PointType, name: &str, arities: &[bool], path: &str, (from, to): (i64, i64), query: &Query) -> Query {
        let shown = |value: i64, open: i64| match kind.representation {
            None if value != open => Some(Bson::DateTime(DateTime::from_millis(value))),
            Some("double") if value != encode(if open < 0 { -f64::MAX } else { f64::MAX }) => Some(decode(value).into()),
            Some("int64") if value != open => Some(value.into()),
            _ => None,
        };
        let mut args = doc! {"path": path};
        args.extend(kind.representation.map(|representation| ("representation".to_owned(), representation.into())));
        args.extend(shown(from, i64::MIN).map(|from| ("gte".to_owned(), from)));
        args.extend(shown(to, i64::MAX).map(|to| ("lte".to_owned(), to)));
        let values = arities.iter().flat_map(|multiple| self.column(path, *multiple));
        let values: Vec<_> = values.filter_map(|(doc, value)| Some((doc, [kind.encode(&value)?]))).collect();
        let field = self.typed_field(name, path);
        let rewritten = self.rewritten_points(&field, &values, &[(from, to)], arities.contains(&false), query);
        query.clone().leaf("PointRangeQuery", Some(args), format!("{field}:[{from} TO {to}]")).rewriting_to(rewritten)
    }

    /// `InQueryFactory`, on one path or on several.
    pub(super) fn in_values(&self, query: &Query) -> Option<Query> {
        let paths = match query {
            Query::Typed(..) => vec![query],
            Query::Boolean(clauses) if !clauses.is_empty() => clauses.iter().map(|(_, clause)| clause).collect(),
            _ => return None,
        };
        let mut nodes = Vec::new();
        for query in &paths {
            let Query::Typed(path, Predicate::In(values)) = query else {
                return None;
            };
            let first = values.first()?;
            match first {
                Value::Long(_) | Value::Double(_) => {
                    nodes.extend([INT64, DOUBLE].map(|kind| self.point_sets(kind, path, values, query)).concat())
                }
                Value::Date(_) => nodes.extend(self.point_sets(DATE, path, values, query)),
                Value::Token(_) | Value::Uuid(_) if values.len() == 1 && paths.len() == 1 => {
                    return Some(self.equals(path, first, query));
                }
                Value::Token(_) | Value::Uuid(_) => nodes.push(self.term_set(path, values, query)),
                _ => {
                    let mut terms: Vec<(&str, Vec<u8>)> = Vec::new();
                    for term in values.iter().map(keyword_term) {
                        if !terms.contains(&term) || term.0 == "objectId" {
                            terms.push(term);
                        }
                    }
                    nodes.extend(terms.iter().map(|(kind, term)| self.keyword(kind, path, term, query)));
                }
            }
        }
        let bare = paths.len() == 1 && matches!(nodes.as_slice(), [Query::Labeled(Label::OrElse(..), _)]);
        Some(if bare { should(nodes) } else { should(nodes).constant() })
    }

    /// `LongPoint.newSetQuery` on the field for single values and on the one for arrays.
    fn point_sets(&self, kind: PointType, path: &str, values: &[Value], query: &Query) -> Vec<Query> {
        if kind.representation.is_none() {
            self.flag("numericV2Semantics", false);
        }
        let mut points: Vec<i64> = values.iter().filter_map(|value| convert(kind, value)).collect();
        points.sort_unstable();
        points.dedup();
        let text: Vec<String> = points.iter().map(i64::to_string).collect();
        let [single, multiple, _] = kind.names;
        let set = |name| {
            let text = format!("{}:{{{}}}", self.typed_field(name, path), text.join(" "));
            query.clone().leaf("PointInSetQuery", Some(doc! {"path": path, "points": &points}), text)
        };
        vec![set(single), set(multiple)]
    }

    /// `TermInSetQuery`, by the index and by doc values.
    fn term_set(&self, path: &str, values: &[Value], query: &Query) -> Query {
        let mut terms: Vec<(&str, Vec<u8>)> = values.iter().map(keyword_term).collect();
        terms.sort_unstable();
        terms.dedup();
        let kind = terms.first().map_or("", |term| term.0);
        let terms: Vec<String> = terms.iter().map(|(_, term)| java::term(term)).collect();
        let text = format!("{}:({})", self.typed_field(kind, path), terms.join(" "));
        let args = doc! {"path": path, "values": terms};
        // Its rewrite, a `MultiTermQueryDocValuesWrapper`, shows as the query it wraps.
        let by_values = query.clone().leaf("TermInSetQuery", Some(args.clone()), text.clone()).constant();
        let values = query.clone().leaf("TermInSetQuery", Some(args.clone()), text.clone()).rewriting_to(Some(by_values));
        multi_term("TermInSetQuery", Some(args), text, query).labeled(Label::OrElse(OrElse::DocValues, Box::new(values)))
    }

    /// `NumericNearQueryFactory` and `DateNearQueryFactory`.
    fn near(&self, path: &str, origin: &Value, pivot: f64, query: &Query) -> Query {
        let distance = |origin: i64, pivot: i64, query: &Query| {
            let class = "LongDistanceFeatureQuery";
            query.clone().leaf(class, Some(doc! {}), format!("{class}(field=,origin={origin},pivotDistance={pivot})"))
        };
        #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java's long casts")]
        let (long, double, truncated, limit) = match origin {
            Value::Date(origin) => return distance(*origin, pivot as i64, query),
            Value::Long(origin) => (*origin, *origin as f64, pivot as i64, i64::MAX as f64),
            Value::Double(origin) => (*origin as i64, *origin, pivot as i64, i64::MAX as f64),
            _ => return Query::no_docs(""),
        };
        // The numbers of a path are all in the field for integers or all in the one for doubles.
        let is_int64 = self
            .engine
            .types(path, self.engine.embedded_root(path))
            .iter()
            .any(|kind| matches!(kind, FieldType::Number(mapping) if mapping.is_int64()));
        let nothing = Query::Boolean(Vec::new());
        let (integers, doubles) = if is_int64 { (query, &nothing) } else { (&nothing, query) };
        let int64 = if (1.0..=limit).contains(&pivot) && double.abs() <= limit {
            distance(long, truncated, integers)
        } else {
            Query::no_docs("outside representable range for int64-indexed values")
        };
        let near = Near { field: self.typed_field("double", path), path: path.to_owned(), origin: double, pivot };
        let scored = Query::Function(Box::new(distance(encode(double), encode(pivot), doubles)), Expression::Near(Box::new(near)));
        // A NaN is above everything.
        let up_to = Predicate::Range(Bound::Unbounded, Bound::Included(Value::Double(double)));
        let half = |range, side| {
            let within = Query::Boolean(vec![(Occur::Must, query.clone()), (side, Query::Typed(path.to_owned(), up_to.clone()))]);
            let filter = self.point_range(DOUBLE, "double", &[false], path, range, if is_int64 { &nothing } else { &within });
            (Occur::Should, Query::Boolean(vec![(Occur::Filter, filter), (Occur::Should, scored.clone())]))
        };
        let halves =
            vec![half((i64::MIN, encode(double)), Occur::Must), half((encode(double).min(i64::MAX - 1) + 1, i64::MAX), Occur::MustNot)];
        Query::Boolean(vec![(Occur::Should, int64), (Occur::Should, Query::Boolean(halves))])
    }
}

/// The keyword field type of a value and its term.
fn keyword_term(value: &Value) -> (&'static str, Vec<u8>) {
    match value {
        Value::Token(text) => ("token", text.clone().into_bytes()),
        Value::Uuid(id) => ("uuid", bson::Uuid::from_bytes(*id).to_string().into_bytes()),
        Value::ObjectId(id) => ("objectId", id.to_vec()),
        Value::Boolean(value) => ("boolean", if *value { b"T".to_vec() } else { b"F".to_vec() }),
        _ => ("null", b"N".to_vec()),
    }
}

/// How Lucene writes a range of terms, with `show` for each of them.
fn term_range((lower, upper): Bounds<'_>, show: fn(&[u8]) -> String) -> String {
    let term = |bound: &Bound<Value>| match bound {
        Bound::Included(value) | Bound::Excluded(value) => show(&keyword_term(value).1),
        Bound::Unbounded => "*".to_owned(),
    };
    let open = if matches!(lower, Bound::Included(_)) { '[' } else { '{' };
    let close = if matches!(upper, Bound::Included(_)) { ']' } else { '}' };
    format!("{open}{} TO {}{close}", term(lower), term(upper))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `LuceneDoubleConversionUtils.toLong`: the number a double is indexed as, in its order.
fn encode(value: f64) -> i64 {
    let bits = value.to_bits().cast_signed();
    if value.total_cmp(&0.0).is_ge() { bits } else { (i64::MAX ^ bits).wrapping_add(1) }
}

fn decode(value: i64) -> f64 {
    f64::from_bits(if value >= 0 { value } else { (i64::MAX ^ value).wrapping_add(1) }.cast_unsigned())
}

/// A query value as a field of this type indexes it.
fn convert(kind: PointType, value: &Value) -> Option<i64> {
    #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java's casts")]
    match (kind.representation, value) {
        (Some("double"), Value::Long(value)) => Some(encode(*value as f64)),
        (Some("int64"), Value::Double(value)) => Some(*value as i64),
        _ => kind.encode(value),
    }
}

/// `InclusiveRangeFactory`: the least and the greatest number in a range, if there are any.
fn inclusive(kind: PointType, lower: &Bound<Value>, upper: &Bound<Value>) -> Option<(i64, i64)> {
    const LIMIT: f64 = 9_223_372_036_854_775_807.0;
    let int64 = kind.representation == Some("int64");
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java's double to long cast")]
    let edge = |value: &Value, excluded: bool, up: bool| match value {
        Value::Double(value) if int64 => {
            let next = if up { value.next_up().ceil() } else { value.next_down().floor() };
            let inside = if up { value.ceil() } else { value.floor() };
            let value = if excluded { next } else { inside };
            // A bound past the last integer leaves no integers.
            (if up { value <= LIMIT } else { value >= -LIMIT }).then_some(value as i64)
        }
        value if int64 || kind.representation.is_none() => {
            let value = convert(kind, value)?;
            if !excluded {
                Some(value)
            } else if up {
                value.checked_add(1)
            } else {
                value.checked_sub(1)
            }
        }
        value => {
            let value = decode(convert(kind, value)?);
            let moved = if up { value.next_up() } else { value.next_down() };
            Some(encode(if excluded { moved } else { value }))
        }
    };
    let (least, most) = if kind.representation == Some("double") { (encode(-f64::MAX), encode(f64::MAX)) } else { (i64::MIN, i64::MAX) };
    let bound = |bound: &Bound<Value>, open: i64, up: bool| match bound {
        Bound::Unbounded => Some(open),
        Bound::Included(value) => edge(value, false, up),
        Bound::Excluded(value) => edge(value, true, up),
    };
    bound(lower, least, true).zip(bound(upper, most, false)).filter(|(from, to)| from <= to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::open_below(INT64, Bound::Unbounded, Bound::Included(Value::Long(3)), Some((i64::MIN, 3)))]
    #[case::excluded_integers(INT64, Bound::Excluded(Value::Long(1)), Bound::Excluded(Value::Long(5)), Some((2, 4)))]
    #[case::fractions_round_inwards(INT64, Bound::Included(Value::Double(1.5)), Bound::Included(Value::Double(3.5)), Some((2, 3)))]
    #[case::no_integer_in_between(INT64, Bound::Included(Value::Double(1.2)), Bound::Included(Value::Double(1.8)), None)]
    #[case::integers_as_doubles(DOUBLE, Bound::Included(Value::Long(2)), Bound::Included(Value::Long(2)), Some((0x4000_0000_0000_0000, 0x4000_0000_0000_0000)))]
    #[case::dates(DATE, Bound::Included(Value::Date(5)), Bound::Excluded(Value::Date(9)), Some((5, 8)))]
    fn a_range_has_a_least_and_a_greatest_number(
        #[case] kind: PointType,
        #[case] lower: Bound<Value>,
        #[case] upper: Bound<Value>,
        #[case] expected: Option<(i64, i64)>,
    ) {
        assert_eq!(inclusive(kind, &lower, &upper), expected);
    }

    /// `e.n` is embedded at `e`, so root documents have no field for it.
    #[rstest::rstest]
    #[case::root_documents(None, "MatchNoDocsQuery(\"empty BooleanQuery\")")]
    #[case::the_embedded_documents(Some("e"), concat!(
        "ConstantScore(IndexOrDocValuesQuery(indexQuery=$embedded:1/e/$type:double/e.n:[4621256167635550208 TO 4621256167635550208], ",
        "dvQuery=$embedded:1/e/$type:double/e.n:[4621256167635550208 TO 4621256167635550208]))"
    ))]
    fn a_path_names_a_field_of_the_documents_that_the_query_runs_on(#[case] root: Option<&str>, #[case] expected: &str) {
        let definition = doc! {"mappings": {"fields": {"e": {"type": "embeddedDocuments", "fields": {"n": {"type": "number"}}}}}};
        let mut engine = crate::engine::Engine::new("default", &definition);
        engine.upsert(&doc! {"_id": 1, "e": [{"n": 9}, {"n": 5}]});
        let nine = || Bound::Included(Value::Long(9));
        let query = Query::Typed("e.n".to_owned(), Predicate::Range(nine(), nine()));
        let query = Converter::new(&engine, &definition, false).convert(&query, root);
        assert_eq!(query.rewrite().text(), expected);
    }

    #[rstest::rstest]
    #[case::root_documents(None, "$type:string/e.s:cat")]
    #[case::the_embedded_documents(Some("e"), "$embedded:1/e/$type:string/e.s:cat")]
    fn a_string_path_names_a_field_of_the_documents_that_the_query_runs_on(#[case] root: Option<&str>, #[case] expected: &str) {
        let definition = doc! {"mappings": {"fields": {"e": {"type": "embeddedDocuments", "fields": {"s": {"type": "string"}}}}}};
        let engine = crate::engine::Engine::new("default", &definition);
        let query = Query::term(&crate::engine::FieldName::path("e.s"), "cat");
        assert_eq!(Converter::new(&engine, &definition, false).convert(&query, root).text(), expected);
    }

    #[test]
    fn doubles_are_indexed_in_their_order() {
        let numbers = [f64::NEG_INFINITY, -2.5, 0.0, 1e-300, 2.0, f64::INFINITY];
        assert!(numbers.map(encode).is_sorted());
        assert_eq!(numbers.map(|number| decode(encode(number))).map(f64::to_bits), numbers.map(f64::to_bits));
    }
}
