//! The `near` and `exists` operators: documents scored by the distance of a number, date
//! or point to an origin, and documents that have a path (`NearQueryFactory`,
//! `GeoNearQueryFactory`, `ExistsQueryFactory`).

use serde::Deserialize;

use super::options::{Positive, Score};
use super::typed_geo::on_geo_paths;
use super::typed_value::{FieldPath, Point, Scalar, field_paths};
use super::{Operator, Paths};
use crate::bsonx::OneOrMore;
use crate::engine::{Engine, Occur, Predicate, Query, Value};

#[derive(Debug, Deserialize)]
pub struct Near {
    score: Option<Score>,
    path: OneOrMore<FieldPath>,
    origin: Origin,
    pivot: Positive,
}

/// A number, a date, or a point.
#[derive(Debug, Deserialize)]
#[serde(try_from = "Point")]
struct Origin(Value);

impl TryFrom<Point> for Origin {
    type Error = String;

    fn try_from(point: Point) -> Result<Self, Self::Error> {
        match point {
            Point::Geo(point) => Ok(Self(Value::Point(point.coordinates.0.y, point.coordinates.0.x))),
            Point::Value(Scalar(origin @ (Value::Long(_) | Value::Double(_) | Value::Date(_)))) => Ok(Self(origin)),
            Point::Value(Scalar(other)) => Err(format!("Unsupported type: {}", other.kind())),
        }
    }
}

impl Operator for Near {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let near = Predicate::Near(self.origin.0.clone(), self.pivot.0);
        if matches!(self.origin.0, Value::Point(..)) {
            return on_geo_paths(index, self.score.as_ref(), &self.path.0, &near, "near with a geo point origin");
        }
        if matches!(self.origin.0, Value::Date(_)) && self.pivot.0 < 1.0 {
            // Dates are whole numbers of milliseconds.
            return Err("pivotDistance must be > 0, got 0".into());
        }
        let queries = self.path.0.iter().map(|FieldPath(path)| Query::Typed(path.clone(), near.clone()));
        Score::apply(self.score.as_ref(), index, Query::compose(queries.collect(), Occur::Should))
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(field_paths(&self.path.0, self.score.as_ref()))
    }
}

#[derive(Debug, Deserialize)]
pub struct Exists {
    score: Option<Score>,
    path: String,
}

impl Operator for Exists {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        // `LuceneConfig.MAX_TERM_CHAR_LENGTH`: the path is a term of the field names field.
        if self.path.chars().count() > 8191 {
            return Err("Field name length in exists query must not exceed 8191 characters".to_owned());
        }
        Score::apply(self.score.as_ref(), index, Query::Exists(self.path.clone()))
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(Paths::new([self.path.clone()], self.score.as_ref()))
    }
}
