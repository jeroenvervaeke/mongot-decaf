//! The geo operators: `geoWithin`, `geoShape` and `near` with a GeoJSON origin
//! (`GeoQueryFactory`, `GeoNearQueryFactory`).

use geo::{Geometry as Leaf, GeometryCollection};
use serde::Deserialize;
use serde::de::{self, Deserializer};

use super::options::{NonNegative, Rule, Score, Valid};
use super::typed_value::{FieldPath, field_paths};
use super::{Operator, Paths};
use crate::bsonx::OneOrMore;
use crate::engine::{Engine, GeoPoint, Geometry, Kind, Occur, Predicate, Query, Region, Relation};

/// The same predicate on each path, each of which must be a `geo` field; `problem` names the
/// operator in the error for a path that is not.
pub(super) fn on_geo_paths(
    index: &Engine,
    score: Option<&Score>,
    paths: &[FieldPath],
    predicate: &Predicate,
    problem: &str,
) -> Result<Query, String> {
    let shapes = matches!(predicate, Predicate::Relates(..));
    let suffix = if shapes { " with indexShapes=true" } else { "" };
    let mut queries = Vec::new();
    for FieldPath(path) in paths {
        if !index.is_geo(path, shapes) {
            return Err(format!("{problem} requires path '{path}' to be indexed as 'geo'{suffix}"));
        }
        queries.push(Query::Typed(path.clone(), predicate.clone()));
    }
    Score::apply(score, index, Query::compose(queries, Occur::Should))
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "Within")]
pub struct GeoWithin {
    score: Option<Score>,
    path: OneOrMore<FieldPath>,
    region: Region,
}

#[derive(Debug, Deserialize)]
struct Within {
    score: Option<Score>,
    path: OneOrMore<FieldPath>,
    circle: Option<Circle>,
    #[serde(rename = "box")]
    rectangle: Option<Valid<Corners>>,
    #[serde(default, deserialize_with = "polygons")]
    geometry: Option<Vec<Leaf>>,
}

#[derive(Debug, Deserialize)]
struct Circle {
    center: GeoPoint,
    radius: NonNegative,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Corners {
    bottom_left: GeoPoint,
    top_right: GeoPoint,
}

impl Rule for Corners {
    fn problem(&self) -> Option<&'static str> {
        let (bottom_left, top_right) = (self.bottom_left.coordinates.0, self.top_right.coordinates.0);
        if bottom_left.x >= top_right.x {
            Some("bottomLeft.longitude must be smaller than topRight.longitude")
        } else if bottom_left.y >= top_right.y {
            Some("bottomLeft.latitude must be smaller than topRight.latitude")
        } else {
            None
        }
    }
}

/// A polygon or a multipolygon (`GeoWithinOperator.Fields.isPolygon`).
fn polygons<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<Leaf>>, D::Error> {
    let geometry = Geometry::deserialize(deserializer)?;
    let polygon = matches!(geometry.kind, Kind::Polygon | Kind::MultiPolygon);
    if polygon { Ok(Some(geometry.leaves)) } else { Err(de::Error::custom("Geometry must be a Polygon")) }
}

impl TryFrom<Within> for GeoWithin {
    type Error = &'static str;

    fn try_from(within: Within) -> Result<Self, Self::Error> {
        let region = match (within.circle, within.rectangle, within.geometry) {
            (Some(circle), None, None) => Region::circle(circle.center.coordinates.0, circle.radius.0),
            (None, Some(Valid(corners)), None) => Region::rectangle(corners.bottom_left.coordinates.0, corners.top_right.coordinates.0),
            (None, None, Some(polygons)) => Region::Polygons(polygons),
            (None, None, None) => return Err("one of [circle, box, geometry] must be present"),
            _ => return Err("only one of [circle, box, geometry] may be present"),
        };
        Ok(Self { score: within.score, path: within.path, region })
    }
}

impl Operator for GeoWithin {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        on_geo_paths(index, self.score.as_ref(), &self.path.0, &Predicate::Within(self.region.clone()), "geoWithin")
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(field_paths(&self.path.0, self.score.as_ref()))
    }
}

pub type GeoShape = Valid<Shape>;

#[derive(Debug, Deserialize)]
pub struct Shape {
    geometry: Geometry,
    relation: Relation,
    score: Option<Score>,
    path: OneOrMore<FieldPath>,
}

impl Rule for Shape {
    /// `GeoShapeOperator.validShapeAndRelations`.
    fn problem(&self) -> Option<&'static str> {
        let (leaves, within) = (&self.geometry.leaves, self.relation == Relation::Within);
        if leaves.is_empty() {
            Some("must be more than one geometry present")
        } else if within && leaves.iter().any(|leaf| matches!(leaf, Leaf::Point(_))) {
            Some("cannot use relation 'within' with points")
        } else if within && leaves.iter().any(|leaf| matches!(leaf, Leaf::LineString(_))) {
            Some("cannot use relation 'within' with lines")
        } else {
            None
        }
    }
}

impl Operator for GeoShape {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let geometry = GeometryCollection::from_iter(self.0.geometry.leaves.iter().cloned());
        let relates = Predicate::Relates(self.0.relation, Box::new(geometry));
        on_geo_paths(index, self.0.score.as_ref(), &self.0.path.0, &relates, "geoShape")
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(field_paths(&self.0.path.0, self.0.score.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use bson::{Document, doc};

    use crate::bsonx::Context;
    use crate::engine::Engine;
    use crate::query::parse_operator;

    fn point(lon: f64, lat: f64) -> Document {
        doc! {"type": "Point", "coordinates": [lon, lat]}
    }

    fn square(from: f64, to: f64) -> Document {
        doc! {"type": "Polygon", "coordinates": [[[from, from], [to, from], [to, to], [from, to], [from, from]]]}
    }

    fn places() -> Engine {
        let fields = doc! {"loc": {"type": "geo"}, "shape": {"type": "geo", "indexShapes": true}, "name": {"type": "string"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": false, "fields": fields}});
        let documents = [
            doc! {"_id": 1, "name": "origin", "loc": point(0.0, 0.0), "shape": point(0.0, 0.0)},
            doc! {"_id": 2, "name": "near", "loc": point(1.0, 1.0), "shape": {"type": "LineString", "coordinates": [[0.0, 0.0], [2.0, 2.0]]}},
            doc! {"_id": 3, "name": "far", "loc": point(10.0, 10.0), "shape": square(9.0, 11.0)},
            doc! {"_id": 4, "name": "south west", "loc": point(-1.0, -1.0)},
            doc! {"_id": 5, "name": "nowhere"},
        ];
        documents.iter().for_each(|document| engine.upsert(document));
        engine
    }

    /// The `_id` and score of each match, or the error text.
    fn run(query: Document) -> Result<Vec<(i32, f32)>, String> {
        let engine = places();
        let operator = parse_operator(&Context::root(), &query).map_err(|e| e.to_string())?;
        let hits = operator.query(&engine)?.run(&engine);
        Ok(hits.iter().filter_map(|(doc, score)| Some((engine.id_of(*doc)?.as_i32()?, *score))).collect())
    }

    fn shape(relation: &str, geometry: Document) -> Document {
        doc! {"geoShape": {"path": "shape", "relation": relation, "geometry": geometry}}
    }

    #[rstest::rstest]
    #[case(doc! {"geoWithin": {"path": "loc", "box": {"bottomLeft": point(-0.5, -0.5), "topRight": point(1.5, 1.5)}}}, &[(1, 1.0), (2, 1.0)])]
    #[case(doc! {"geoWithin": {"path": "loc", "box": {"bottomLeft": point(0.0, 0.0), "topRight": point(1.0, 1.0)}}}, &[(1, 1.0), (2, 1.0)])]
    #[case(doc! {"geoWithin": {"path": "loc", "circle": {"center": point(0.0, 0.0), "radius": 200_000}}}, &[(1, 1.0), (2, 1.0), (4, 1.0)])]
    #[case(doc! {"geoWithin": {"path": "loc", "circle": {"center": point(0.0, 0.0), "radius": 100_000}}}, &[(1, 1.0)])]
    #[case(doc! {"geoWithin": {"path": "loc", "geometry": square(-2.0, 2.0)}}, &[(1, 1.0), (2, 1.0), (4, 1.0)])]
    #[case(doc! {"geoWithin": {"path": "loc", "geometry": {"type": "MultiPolygon", "coordinates": [square(-2.0, 2.0).get_array("coordinates").unwrap(), square(9.5, 10.5).get_array("coordinates").unwrap()]}}}, &[(1, 1.0), (2, 1.0), (3, 1.0), (4, 1.0)])]
    #[case(shape("intersects", square(-1.0, 3.0)), &[(1, 1.0), (2, 1.0)])]
    #[case(shape("within", square(-1.0, 3.0)), &[(1, 1.0), (2, 1.0)])]
    #[case(shape("disjoint", square(-1.0, 3.0)), &[(3, 1.0)])]
    #[case(shape("contains", point(10.0, 10.0)), &[(3, 1.0)])]
    #[case(shape("intersects", doc! {"type": "LineString", "coordinates": [[-1.0, 1.0], [3.0, 1.0]]}), &[(2, 1.0)])]
    #[case(shape("intersects", doc! {"type": "GeometryCollection", "geometries": [point(10.0, 10.0), square(-0.5, 0.5)]}), &[(1, 1.0), (2, 1.0), (3, 1.0)])]
    #[case(doc! {"near": {"path": "loc", "origin": point(0.0, 0.0), "pivot": 100_000}}, &[(1, 1.0), (2, 0.388_727_55), (3, 0.059_933_256), (4, 0.388_727_52)])]
    fn geo_operators_match_and_score(#[case] query: Document, #[case] hits: &[(i32, f32)]) {
        assert_eq!(run(query), Ok(hits.to_vec()));
    }

    #[rstest::rstest]
    #[case(doc! {"geoWithin": {"path": "name", "circle": {"center": point(0.0, 0.0), "radius": 1}}}, "geoWithin requires path 'name' to be indexed as 'geo'")]
    #[case(doc! {"geoWithin": {"path": "loc", "geometry": null}}, "\"geoWithin\" one of [circle, box, geometry] must be present")]
    #[case(doc! {"geoWithin": {"path": "loc", "box": {"bottomLeft": point(1.0, 2.0), "topRight": point(3.0, 4.0)}, "geometry": square(-2.0, 2.0)}}, "\"geoWithin\" only one of [circle, box, geometry] may be present")]
    #[case(doc! {"geoWithin": {"path": "loc", "geometry": point(1.0, 2.0)}}, "\"geoWithin.geometry\" Geometry must be a Polygon")]
    #[case(doc! {"geoWithin": {"path": "loc", "geometry": {}}}, "\"geoWithin.geometry.type\" is required")]
    #[case(doc! {"geoWithin": {"path": "loc", "geometry": {"type": "polygon"}}}, "\"geoWithin.geometry.type\" must be one of [GeometryCollection, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon]")]
    #[case(doc! {"geoWithin": {"path": "loc", "geometry": {"type": "Polygon", "coordinates": [[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]]}}}, "\"geoWithin.geometry.coordinates[0]\" polygon rings must be closed (last position == first position)")]
    #[case(doc! {"geoWithin": {"path": "loc", "geometry": {"type": "Polygon", "coordinates": [[[0.0, 0.0], [1.0, 0.0], [0.0, 0.0]]]}}}, "\"geoWithin.geometry.coordinates[0]\" at least 4 positions must be present (found 3)")]
    #[case(doc! {"geoWithin": {"path": "loc", "circle": {"center": {"type": "Point", "coordinates": [1.0]}, "radius": 3}}}, "\"geoWithin.circle.center.coordinates\" at least 2 numbers must be present in a coordinate")]
    #[case(doc! {"geoWithin": {"path": "loc", "circle": {"center": {"type": "Point", "extra field": "x", "coordinates": [1.0, 2.0]}, "radius": 3}}}, "\"geoWithin.circle.center\" unrecognized field \"extra field\". Expected fields are: coordinates, type")]
    #[case(doc! {"geoWithin": {"path": "loc", "circle": {"center": square(-2.0, 2.0), "radius": 3}}}, "\"geoWithin.circle.center.type\" Expected type to be Point, got Polygon")]
    #[case(doc! {"geoWithin": {"path": "loc", "circle": {"center": point(0.0, 0.0), "radius": -1}}}, "\"geoWithin.circle.radius\" cannot be negative")]
    #[case(doc! {"geoWithin": {"path": "loc", "box": {"bottomLeft": point(3.0, 0.0), "topRight": point(1.0, 2.0)}}}, "\"geoWithin.box\" bottomLeft.longitude must be smaller than topRight.longitude")]
    #[case(doc! {"geoWithin": {"path": "loc", "box": {"bottomLeft": point(0.0, 3.0), "topRight": point(1.0, 2.0)}}}, "\"geoWithin.box\" bottomLeft.latitude must be smaller than topRight.latitude")]
    #[case(doc! {"geoWithin": {"path": {"value": "loc", "multi": "m"}, "circle": {"center": point(1.0, 2.0), "radius": 3}}}, "\"geoWithin.path\" multi field not permitted for this operator")]
    #[case(doc! {"geoShape": {"path": "loc", "relation": "intersects", "geometry": square(-1.0, 3.0)}}, "geoShape requires path 'loc' to be indexed as 'geo' with indexShapes=true")]
    #[case(doc! {"geoShape": {"path": "shape", "relation": null, "geometry": point(10.0, 12.0)}}, "\"geoShape.relation\" is required")]
    #[case(shape("not a relation", point(10.0, 12.0)), "\"geoShape.relation\" must be one of [contains, disjoint, intersects, within]")]
    #[case(doc! {"geoShape": {"path": "shape", "relation": "within"}}, "\"geoShape.geometry\" is required")]
    #[case(shape("disjoint", doc! {"type": "GeometryCollection", "geometries": []}), "\"geoShape\" must be more than one geometry present")]
    #[case(shape("within", point(10.0, 12.0)), "\"geoShape\" cannot use relation 'within' with points")]
    #[case(shape("within", doc! {"type": "LineString", "coordinates": [[10.0, 12.0], [11.0, 13.0]]}), "\"geoShape\" cannot use relation 'within' with lines")]
    #[case(shape("within", doc! {"type": "GeometryCollection", "geometries": [square(-1.0, 3.0), point(1.0, 1.0)]}), "\"geoShape\" cannot use relation 'within' with points")]
    #[case(doc! {"near": {"path": "name", "origin": point(0.0, 0.0), "pivot": 1000}}, "near with a geo point origin requires path 'name' to be indexed as 'geo'")]
    #[case(doc! {"range": {"path": "loc", "lt": {"type": "Point"}}}, "\"range.lt.coordinates\" is required")]
    #[case(doc! {"range": {"path": "loc", "lt": point(10.0, 12.0)}}, "\"range\" range operator does not support GEO point type")]
    fn invalid_geo_queries_are_rejected_with_the_reference_text(#[case] query: Document, #[case] error: &str) {
        assert_eq!(run(query), Err(error.to_owned()));
    }
}
