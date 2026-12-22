//! The `range` operator: documents with a value at a path between two bounds of one type
//! (`RangeOperator`, `RangeQueryFactory`).

use std::cmp::Ordering;
use std::ops::Bound;

use serde::Deserialize;

use super::options::{NonEmpty, Score};
use super::typed_value::{FieldPath, Point, Scalar, field_paths};
use super::{Operator, Paths};
use crate::bsonx::{OneOrMany, OneOrMore};
use crate::engine::{Engine, Occur, Predicate, Query, Value};

#[derive(Debug, Deserialize)]
#[serde(try_from = "Options")]
pub struct Range {
    score: Option<Score>,
    path: OneOrMore<FieldPath>,
    lower: Bound<Value>,
    upper: Bound<Value>,
}

#[derive(Debug, Deserialize)]
struct Options {
    lt: Option<Point>,
    lte: Option<Point>,
    gt: Option<Point>,
    gte: Option<Point>,
    score: Option<Score>,
    path: OneOrMore<FieldPath>,
    #[serde(rename = "doesNotAffect")]
    _does_not_affect: Option<OneOrMany<NonEmpty>>,
}

impl TryFrom<Options> for Range {
    type Error = &'static str;

    /// The checks of `RangeOperator.fromBson` and `RangeBound.validate`, in their order.
    fn try_from(options: Options) -> Result<Self, Self::Error> {
        let Options { lt, lte, gt, gte, score, path, .. } = options;
        if gt.is_some() && gte.is_some() {
            return Err("at most one of [gt, gte] may be present");
        }
        if lt.is_some() && lte.is_some() {
            return Err("at most one of [lt, lte] may be present");
        }
        let (from, to) = (gte.is_some(), lte.is_some());
        let (lower, upper) = (gt.or(gte), lt.or(lte));
        let kind = |point: &Point| if let Point::Value(Scalar(value)) = point { Some(value.kind()) } else { None };
        match (&lower, &upper) {
            (None, None) => return Err("must specify at least one of [lt, lte, gt, gte]"),
            (Some(lower), Some(upper)) if kind(lower) != kind(upper) => return Err("bounds must be of the same type"),
            _ => {}
        }
        let value = |point: Option<Point>| match point {
            Some(Point::Value(Scalar(Value::Boolean(_)))) => Err("range operator does not support BOOLEAN point type"),
            Some(Point::Geo(_)) => Err("range operator does not support GEO point type"),
            Some(Point::Value(Scalar(value))) => Ok(Some(value)),
            None => Ok(None),
        };
        let (lower, upper) = (value(lower)?, value(upper)?);
        // A bound that is not a number is in order with every other bound.
        let nan = |value: &&Value| matches!(value, Value::Double(value) if value.is_nan());
        let bounds = lower.as_ref().zip(upper.as_ref()).filter(|(lower, upper)| nan(lower) == nan(upper));
        match bounds.and_then(|(lower, upper)| lower.compare(upper)) {
            Some(Ordering::Greater) => return Err("gt/gte must not be greater than lt/lte"),
            Some(Ordering::Equal) if !(from && to) => return Err("bounds must both be inclusive if they are equal"),
            _ => {}
        }
        let bound = |value: Option<Value>, inclusive| match value {
            Some(value) if inclusive => Bound::Included(value),
            Some(value) => Bound::Excluded(value),
            None => Bound::Unbounded,
        };
        Ok(Self { score, path, lower: bound(lower, from), upper: bound(upper, to) })
    }
}

impl Operator for Range {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let mut queries = Vec::new();
        for FieldPath(path) in &self.path.0 {
            let normalized = |bound: &Bound<Value>| {
                Ok::<_, String>(match bound {
                    Bound::Included(value) => Bound::Included(index.normalized(path, value)?),
                    Bound::Excluded(value) => Bound::Excluded(index.normalized(path, value)?),
                    Bound::Unbounded => Bound::Unbounded,
                })
            };
            let range = Predicate::Range(normalized(&self.lower)?, normalized(&self.upper)?);
            queries.push(Query::Typed(path.clone(), range));
        }
        Score::apply(self.score.as_ref(), index, Query::compose(queries, Occur::Should))
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(field_paths(&self.path.0, self.score.as_ref()))
    }
}
