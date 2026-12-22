//! Queries over points: what Lucene's `PointRangeQuery` rewrites to, and the queries of a `geo`
//! field (`GeoQueryFactory`).

use std::borrow::Cow;
use std::collections::HashSet;

use bson::doc;
use geo::{Geometry, LineString};

use super::Converter;
use crate::engine::{DocId, Occur, Query, Region, Relation, Value};
use crate::java;

impl Converter<'_> {
    /// `PointRangeQuery.rewrite`, for the values that the field has: what the bounds of every
    /// dimension make of it. `existing` says whether doc values tell which documents have any.
    pub(super) fn rewritten_points<T: PartialOrd + Copy, const N: usize>(
        &self,
        field: &str,
        values: &[(DocId, [T; N])],
        bounds: &[(T, T); N],
        existing: bool,
        query: &Query,
    ) -> Option<Query> {
        let inside = |(value, (from, to)): (&T, &(T, T))| value >= from && value <= to;
        let dimension = |at: usize| values.iter().filter_map(move |(_, value)| value.get(at));
        let outside = |(at, (from, to)): (usize, &(T, T))| dimension(at).all(|value| value < from) || dimension(at).all(|value| value > to);
        if bounds.iter().enumerate().any(outside) {
            return Some(Query::no_docs(""));
        }
        if !values.iter().all(|(_, value)| value.iter().zip(bounds).all(inside)) {
            return None;
        }
        let docs: HashSet<DocId> = values.iter().map(|(doc, _)| *doc).collect();
        if docs.len() == self.engine.max_doc() {
            return Some(Query::MatchAll);
        }
        existing.then(|| query.clone().leaf("FieldExistsQuery", None, format!("FieldExistsQuery [field={field}]")))
    }

    pub(super) fn within(&self, path: &str, region: &Region, query: &Query) -> Query {
        let field = self.typed_field("geoPoint", path);
        let number = java::number::<f64>;
        match region {
            Region::Box(latitudes, longitudes) => {
                let bounds = [latitudes, longitudes].map(|range| (*range.start(), *range.end()));
                let [latitudes, longitudes] = bounds.map(|(from, to)| format!("[{} TO {}]", number(from), number(to)));
                let values = [false, true].into_iter().flat_map(|multiple| self.column(path, multiple));
                let point = |(doc, value): (DocId, Cow<'_, Value>)| {
                    if let Value::Point(lat, lon) = value.as_ref() { Some((doc, [*lat, *lon])) } else { None }
                };
                let values: Vec<_> = values.filter_map(point).collect();
                let rewritten = self.rewritten_points(&field, &values, &bounds, true, query);
                // Lucene's query for a box has no name.
                query.clone().leaf("", None, format!("{field}:{latitudes},{longitudes}")).rewriting_to(rewritten)
            }
            Region::Circle(center, radius, _) => {
                let text = format!("{field}:{},{} +/- {} meters", number(center.y), number(center.x), number(*radius));
                query.clone().leaf("LatLonPointDistanceQuery", Some(doc! {}), text)
            }
            Region::Polygons(polygons) => shapes("LatLonPointQuery", &field, polygons, query),
        }
    }

    /// `LatLonShape.newGeometryQuery`.
    pub(super) fn relates(&self, path: &str, relation: Relation, geometries: &[Geometry], query: &Query) -> Query {
        let field = self.typed_field("geoShape", path);
        if relation != Relation::Contains || geometries.len() == 1 {
            return shapes("LatLonShapeQuery", &field, geometries, query);
        }
        let one = |geometry| {
            let alone = Query::Typed(
                path.to_owned(),
                crate::engine::Predicate::Relates(relation, Box::new(vec![Geometry::clone(geometry)].into())),
            );
            (Occur::Must, shapes("LatLonShapeQuery", &field, std::slice::from_ref(geometry), &alone))
        };
        Query::Boolean(geometries.iter().map(one).collect()).constant()
    }
}

fn shapes(class: &'static str, field: &str, geometries: &[Geometry], query: &Query) -> Query {
    let shapes: String = geometries.iter().map(|geometry| format!("{},", shape(geometry))).collect();
    let args = (class == "LatLonShapeQuery").then(|| doc! {});
    query.clone().leaf(class, args, format!("{class}: field={field}:[{shapes}]"))
}

/// `toString` of Lucene's `Point`, `Line` and `Polygon`.
fn shape(geometry: &Geometry) -> String {
    let pair = |first: f64, second: f64| format!("[{}, {}]", java::number(first), java::number(second));
    let ring = |ring: &LineString| format!("Polygon{}", ring.coords().map(|at| pair(at.y, at.x) + " ").collect::<String>());
    match geometry {
        Geometry::Point(point) => format!("Point({},{})", java::number(point.x()), java::number(point.y())),
        Geometry::LineString(line) => format!("Line({})", line.coords().map(|at| pair(at.x, at.y)).collect::<String>()),
        Geometry::Polygon(polygon) => {
            let holes: Vec<String> = polygon.interiors().iter().map(ring).collect();
            let holes = if holes.is_empty() { String::new() } else { format!(", holes=[{}]", holes.join(", ")) };
            ring(polygon.exterior()) + &holes
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use geo::{Coord, line_string, point, polygon};

    use super::*;
    use crate::engine::Engine;

    /// Two points, the first document at (1, 1) and the second at (5, 5).
    fn rewritten(region: Region) -> (String, String) {
        let definition = doc! {"mappings": {"fields": {"g": {"type": "geo"}}}};
        let mut engine = Engine::new("default", &definition);
        for at in [1, 5] {
            engine.upsert(&doc! {"_id": at, "g": {"type": "Point", "coordinates": [at, at]}});
        }
        let query = Query::Typed("g".to_owned(), crate::engine::Predicate::Within(region));
        let query = Converter::new(&engine, &definition, false).convert(&query, None);
        (query.text(), query.rewrite().text())
    }

    // The texts are Lucene's.
    #[rstest::rstest]
    #[case::some_points(0.0, 3.0, "$type:geoPoint/g:[0.0 TO 2.999999988824129],[0.0 TO 2.999999988824129]")]
    #[case::every_point(0.0, 10.0, "*:*")]
    #[case::no_point(6.0, 7.0, "MatchNoDocsQuery(\"\")")]
    fn a_box_is_a_range_of_points(#[case] from: f64, #[case] to: f64, #[case] expected: &str) {
        let region = Region::rectangle(Coord { x: from, y: from }, Coord { x: to, y: to });
        assert_eq!(rewritten(region).1, expected);
    }

    #[test]
    fn a_circle_shows_its_center_and_radius() {
        let region = Region::circle(Coord { x: -2.0, y: 1.5 }, 1000.0);
        assert_eq!(rewritten(region).0, "$type:geoPoint/g:1.5,-2.0 +/- 1000.0 meters");
    }

    #[rstest::rstest]
    #[case(point!(x: 2.0, y: 1.0).into(), "Point(2.0,1.0)")]
    #[case(line_string![(x: 3.0, y: 1.0), (x: 4.25, y: 2.0)].into(), "Line([3.0, 1.0][4.25, 2.0])")]
    #[case(
        polygon!(exterior: [(x: 0.0, y: 0.0), (x: 10.0, y: 0.0), (x: 10.0, y: 10.5)], interiors: [[(x: 2.0, y: 2.0), (x: 3.0, y: 2.0), (x: 3.0, y: 3.0)]]).into(),
        "Polygon[0.0, 0.0] [0.0, 10.0] [10.5, 10.0] [0.0, 0.0] , holes=[Polygon[2.0, 2.0] [2.0, 3.0] [3.0, 3.0] [2.0, 2.0] ]"
    )]
    fn shapes_print_as_lucene_prints_them(#[case] geometry: Geometry, #[case] expected: &str) {
        assert_eq!(shape(&geometry), expected);
    }
}
