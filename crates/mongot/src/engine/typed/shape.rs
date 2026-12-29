//! How indexed shapes relate to the geometries of a `geoShape`, as Lucene decides it for the triangles
//! that it cuts a shape into (`LatLonShapeQuery`, `Polygon2D`, `Line2D`, `Point2D`).

use geo::{BoundingRect, Coord, Geometry as Leaf, GeometryCollection, LineString, MapCoords, Polygon, Rect};
use serde::{Deserialize, Serialize};

use super::geo::snapped;
use super::tessellate::{Corners, tessellate};

/// A triangle of an indexed polygon, on the grid. A line is one whose corners are at two places, and a
/// point has them all at one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Triangle {
    corners: Corners,
    bounds: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Relation {
    Contains,
    Disjoint,
    Intersects,
    Within,
}

impl Triangle {
    /// The triangles of a geometry. A polygon that Lucene cannot cut up has none.
    pub fn of(leaf: &Leaf) -> Vec<Self> {
        let triangles = match leaf {
            Leaf::Point(point) => vec![[(point.0, true); 3]],
            Leaf::LineString(line) => line.lines().map(|edge| [(edge.start, true), (edge.end, true), (edge.start, true)]).collect(),
            Leaf::Polygon(polygon) => tessellate(polygon).unwrap_or_default(),
            _ => Vec::new(),
        };
        triangles.into_iter().map(Self::new).collect()
    }

    /// Corners that are in the same cell of the grid leave a line or a point (`resolveTriangleType`).
    fn new(corners: Corners) -> Self {
        let mut corners = corners.map(|(corner, edge)| (snapped(corner, f64::floor), edge));
        // As `ShapeField.encodeTriangle` the first corner is the leftmost, as the rounding depends on it.
        let [a, b, c] = corners.map(|(corner, _)| corner);
        let is_column = a.x == b.x && a.x == c.x;
        if b.x < a.x || c.x < a.x || (is_column && (b.y < a.y || c.y < a.y)) {
            let second = if is_column { b.y < c.y } else { b.x < c.x };
            corners.rotate_left(if second { 1 } else { 2 });
        }
        let [(a, ab), (b, bc), (c, ca)] = corners;
        // Lucene gives the edges of a triangle that rounding has turned over like this.
        let [(a, ab), (b, bc), (c, ca)] = if orient(a, b, c) < 0 { [(a, bc), (c, bc), (b, ab)] } else { [(a, ab), (b, bc), (c, ca)] };
        let corners = if a == b {
            [(a, bc || ca), (c, bc || ca), (a, bc || ca)]
        } else if a == c {
            [(a, ab || bc), (b, ab || bc), (a, ab || bc)]
        } else if b == c {
            [(a, ab || ca), (b, ab || ca), (a, ab || ca)]
        } else {
            [(a, ab), (b, bc), (c, ca)]
        };
        let least = Coord { x: a.x.min(b.x).min(c.x), y: a.y.min(b.y).min(c.y) };
        let most = Coord { x: a.x.max(b.x).max(c.x), y: a.y.max(b.y).max(c.y) };
        Self { corners, bounds: Rect::new(least, most) }
    }

    fn places(&self) -> [Coord; 3] {
        self.corners.map(|(corner, _)| corner)
    }

    /// Its edges, and whether they are edges of the shape. A line has one, and a point none.
    fn edges(&self) -> impl Iterator<Item = (Coord, Coord, bool)> {
        let [(a, ab), (b, bc), (c, ca)] = self.corners;
        let count = if a == b {
            0
        } else if a == c {
            1
        } else {
            3
        };
        [(a, b, ab), (b, c, bc), (c, a, ca)].into_iter().take(count)
    }

    /// Whether a point is in the triangle or on its edge (`Component2D.pointInTriangle`).
    fn has(&self, point: Coord) -> bool {
        let [a, b, c] = self.places();
        let turns = [orient(point, a, b), orient(point, b, c), orient(point, c, a)];
        within(point, &self.bounds) && !(turns.contains(&1) && turns.contains(&-1))
    }
}

impl Relation {
    /// Whether the relation holds between an indexed shape and the geometries of a query.
    pub fn holds(self, shape: &[Triangle], query: &GeometryCollection) -> bool {
        let areas: Vec<Area<'_>> = query.0.iter().filter_map(Area::new).collect();
        let touched = || shape.iter().any(|triangle| areas.iter().any(|area| area.intersects(triangle)));
        match self {
            Self::Intersects => touched(),
            Self::Disjoint => !touched(),
            Self::Within => shape.iter().all(|triangle| areas.iter().any(|area| area.contains(triangle))),
            Self::Contains => areas.iter().all(|area| {
                let found: Option<Vec<bool>> = shape.iter().map(|triangle| area.is_in(triangle)).collect();
                found.is_some_and(|found| found.contains(&true))
            }),
        }
    }
}

/// A geometry of a query with the box around it.
struct Area<'a> {
    leaf: Geometry<'a>,
    bounds: Rect,
}

enum Geometry<'a> {
    Point(Coord),
    Line(&'a LineString),
    Polygon(&'a Polygon),
    /// A hole, which is an area of its own.
    Ring(&'a LineString),
}

impl<'a> Area<'a> {
    fn new(leaf: &'a Leaf) -> Option<Self> {
        Some(match leaf {
            Leaf::Point(point) => {
                let at = point.map_coords(|at| if at.x == 180.0 || at.y == 90.0 { at } else { snapped(at, f64::ceil) }).0;
                Self { leaf: Geometry::Point(at), bounds: Rect::new(at, at) }
            }
            Leaf::LineString(line) => Self { leaf: Geometry::Line(line), bounds: line.bounding_rect()? },
            Leaf::Polygon(polygon) => Self { leaf: Geometry::Polygon(polygon), bounds: polygon.bounding_rect()? },
            _ => return None,
        })
    }

    fn holes(&self) -> impl Iterator<Item = Area<'a>> {
        let holes = if let Geometry::Polygon(polygon) = self.leaf { polygon.interiors() } else { &[] };
        holes.iter().filter_map(|hole| Some(Area { leaf: Geometry::Ring(hole), bounds: hole.bounding_rect()? }))
    }

    fn ring(&self) -> Option<&'a LineString> {
        match self.leaf {
            Geometry::Point(_) => None,
            Geometry::Line(ring) | Geometry::Ring(ring) => Some(ring),
            Geometry::Polygon(polygon) => Some(polygon.exterior()),
        }
    }

    /// Whether a point is in the area or on its edge.
    fn has(&self, point: Coord) -> bool {
        let on = |from: Coord, to: Coord| within(point, &Rect::new(from, to)) && orient(from, to, point) == 0;
        within(point, &self.bounds)
            && match self.leaf {
                Geometry::Point(own) => own == point,
                Geometry::Line(line) => line.lines().any(|edge| on(edge.start, edge.end)),
                Geometry::Polygon(_) | Geometry::Ring(_) => {
                    self.ring().is_some_and(|ring| crossings(ring, point.x, point.y) != Some(false))
                        && !self.holes().any(|hole| hole.has(point))
                }
            }
    }

    /// Whether an edge of the area crosses an edge of a triangle. Without `touching`, it has to come out on
    /// the other side. As in Lucene two edges on one line cross, if the box of the triangle is not between.
    fn crosses(&self, triangle: &Triangle, from: Coord, to: Coord, touching: bool) -> bool {
        let most = if touching { 0 } else { -1 };
        self.ring().into_iter().flat_map(LineString::lines).any(|edge| {
            let (a, b) = (edge.start, edge.end);
            !apart(&Rect::new(a, b), &triangle.bounds)
                && orient(from, to, a) * orient(from, to, b) <= most
                && orient(a, b, from) * orient(a, b, to) <= most
        })
    }

    fn intersects(&self, triangle: &Triangle) -> bool {
        if apart(&self.bounds, &triangle.bounds) {
            return false;
        }
        if let Geometry::Point(point) = self.leaf {
            return triangle.has(point);
        }
        let touches = triangle.places().iter().any(|corner| self.has(*corner))
            || triangle.edges().any(|(a, b, _)| self.crosses(triangle, a, b, true))
            || self.starts_in(triangle);
        touches && !self.holes().any(|hole| hole.contains(triangle))
    }

    /// Whether the area has all of a triangle. Only a polygon can, and a point can be on a line.
    fn contains(&self, triangle: &Triangle) -> bool {
        let is_area = matches!(self.leaf, Geometry::Polygon(_) | Geometry::Ring(_));
        (is_area || triangle.edges().next().is_none())
            && triangle.places().iter().all(|corner| self.has(*corner))
            && !triangle.edges().any(|(a, b, _)| self.crosses(triangle, a, b, false))
            && !self.holes().any(|hole| triangle.edges().next().is_some() && hole.intersects(triangle))
    }

    /// Whether the area can be inside the shape that a triangle is of: `None` when the triangle shows
    /// that it is not (`WithinRelation`).
    fn is_in(&self, triangle: &Triangle) -> Option<bool> {
        if let Geometry::Point(point) = self.leaf {
            return Some(triangle.has(point));
        }
        let is_area = matches!(self.leaf, Geometry::Polygon(_));
        let is_point = triangle.edges().next().is_none();
        if apart(&self.bounds, &triangle.bounds) {
            return Some(false);
        }
        if (is_area || is_point) && triangle.places().iter().any(|corner| self.has(*corner)) {
            return None;
        }
        let crossed: Vec<bool> = triangle.edges().filter(|(a, b, _)| self.crosses(triangle, *a, *b, true)).map(|(.., edge)| edge).collect();
        let is_triangle = triangle.edges().nth(1).is_some();
        (!crossed.contains(&true)).then(|| is_triangle && (!crossed.is_empty() || self.starts_in(triangle)))
    }

    fn starts_in(&self, triangle: &Triangle) -> bool {
        triangle.edges().nth(1).is_some() && self.ring().and_then(|ring| ring.0.first()).is_some_and(|first| triangle.has(*first))
    }
}

/// The side of the line from `a` to `b` that `c` is on (`GeoUtils.orient`).
fn orient(a: Coord, b: Coord, c: Coord) -> i32 {
    let (left, right) = ((b.x - a.x) * (c.y - a.y), (c.x - a.x) * (b.y - a.y));
    i32::from(left > right) - i32::from(left < right)
}

fn within(point: Coord, bounds: &Rect) -> bool {
    let (from, to) = (bounds.min(), bounds.max());
    point.x >= from.x && point.x <= to.x && point.y >= from.y && point.y <= to.y
}

fn apart(a: &Rect, b: &Rect) -> bool {
    a.max().y < b.min().y || a.min().y > b.max().y || a.max().x < b.min().x || a.min().x > b.max().x
}

/// Whether a ray from the point crosses the ring an odd number of times, or `None` for a point
/// on the ring (`EdgeTree.containsPnPoly`, with its comparisons).
pub(super) fn crossings(ring: &LineString, x: f64, y: f64) -> Option<bool> {
    let mut odd = false;
    for edge in ring.lines() {
        let (x1, y1, x2, y2) = (edge.start.x, edge.start.y, edge.end.x, edge.end.y);
        if (y == y1 && y == y2) || ((y <= y1 && y >= y2) != (y >= y1 && y <= y2)) {
            let between = (x <= x1 && x >= x2) != (x >= x1 && x <= x2);
            if (x == x1 && x == x2) || (between && (x2 - x1) * (y - y1) == (x - x1) * (y2 - y1)) {
                return None;
            }
            if (y1 > y) != (y2 > y) {
                odd ^= x < (x2 - x1) * (y - y1) / (y2 - y1) + x1;
            }
        }
    }
    Some(odd)
}

#[cfg(test)]
mod tests {
    use geo::{line_string, point, polygon};

    use super::*;

    fn square(x: f64, y: f64, side: f64) -> Leaf {
        polygon![(x: x, y: y), (x: x + side, y: y), (x: x + side, y: y + side), (x: x, y: y + side)].into()
    }

    /// Two squares that overlap, as separate shapes of one document.
    fn overlapping() -> Vec<Leaf> {
        vec![square(0.0, 0.0, 4.0), square(3.0, 3.0, 4.0)]
    }

    #[rstest::rstest]
    #[case::a_point_in_one(point!(x: 1.0, y: 1.0).into(), &[Relation::Intersects, Relation::Contains])]
    #[case::a_point_outside(point!(x: 6.0, y: 1.0).into(), &[Relation::Disjoint])]
    #[case::a_square_in_one(square(1.0, 1.0, 1.0), &[Relation::Intersects, Relation::Contains])]
    #[case::a_square_in_both_and_on_an_edge(square(2.0, 2.0, 1.5), &[Relation::Intersects])]
    #[case::a_square_around_both(square(-1.0, -1.0, 9.0), &[Relation::Intersects, Relation::Within])]
    #[case::a_line_through_both(line_string![(x: -1.0, y: -1.0), (x: 8.0, y: 8.0)].into(), &[Relation::Intersects])]
    fn overlapping_shapes_relate_to_a_query(#[case] query: Leaf, #[case] holding: &[Relation]) {
        let shape: Vec<Triangle> = overlapping().iter().flat_map(Triangle::of).collect();
        let query = GeometryCollection::from_iter([query]);
        for relation in [Relation::Contains, Relation::Disjoint, Relation::Intersects, Relation::Within] {
            assert_eq!(relation.holds(&shape, &query), holding.contains(&relation), "{relation:?}");
        }
    }
}
