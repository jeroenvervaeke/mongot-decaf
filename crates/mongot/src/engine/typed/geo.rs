//! Geo: GeoJSON geometries, the points and shapes a `geo` field indexes, and the predicates
//! over them (`LatLonPoint`, `LatLonShape`). Points and shape vertices are compared as Lucene
//! encodes them: rounded down to a 32-bit grid.

use std::fmt;
use std::ops::RangeInclusive;

use bson::{Bson, Document};
use geo::{Coord, Geometry as Leaf, LineString, Polygon};
use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, Visitor};

use super::haversine::{distance_sort_key, haversin_sort_key};
use super::shape::{Triangle, crossings};
use super::{Arity, Draft, Value};
use crate::bsonx::{self, Context, OneOrMore};
use crate::engine::DocId;

/// The options of a `geo` mapping.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GeoMapping {
    pub index_shapes: bool,
}

/// A longitude and a latitude in degrees (`GeoJsonParser.COORDINATE_PAIR`, `GeoUtils`).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "Vec<f64>")]
pub struct Position(pub Coord);

impl TryFrom<Vec<f64>> for Position {
    type Error = String;

    fn try_from(numbers: Vec<f64>) -> Result<Self, Self::Error> {
        match numbers.as_slice() {
            [lon, ..] if lon.abs() > 180.0 => Err(format!("invalid longitude {lon:?}; must be between -180.0 and 180.0")),
            [_, lat, ..] if lat.abs() > 90.0 => Err(format!("invalid latitude {lat:?}; must be between -90.0 and 90.0")),
            [lon, lat, ..] => Ok(Self(Coord { x: *lon, y: *lat })),
            _ => Err("at least 2 numbers must be present in a coordinate".to_owned()),
        }
    }
}

/// `MIN` or more positions: a line of two, or a closed ring of four.
#[derive(Debug, Deserialize)]
#[serde(try_from = "Vec<Position>")]
struct Positions<const MIN: usize>(LineString);

impl<const MIN: usize> TryFrom<Vec<Position>> for Positions<MIN> {
    type Error = String;

    fn try_from(positions: Vec<Position>) -> Result<Self, Self::Error> {
        let line = LineString::from_iter(positions.iter().map(|position| position.0));
        if positions.len() < MIN {
            Err(format!("at least {MIN} positions must be present (found {})", positions.len()))
        } else if MIN == 4 && !line.is_closed() {
            Err("polygon rings must be closed (last position == first position)".to_owned())
        } else {
            Ok(Self(line))
        }
    }
}

type Rings = OneOrMore<Positions<4>>;

/// The type of a GeoJSON object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Kind {
    GeometryCollection,
    LineString,
    MultiLineString,
    MultiPoint,
    MultiPolygon,
    Point,
    Polygon,
}

/// A GeoJSON geometry as its points, lines and polygons (`GeoJsonParser.parseGeometry`,
/// `GeometryFlattener`).
#[derive(Debug)]
pub struct Geometry {
    pub kind: Kind,
    pub leaves: Vec<Leaf>,
}

impl<'de> Deserialize<'de> for Geometry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GeometryVisitor;
        impl<'de> Visitor<'de> for GeometryVisitor {
            type Value = Geometry;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a document")
            }

            /// The type comes first: it says how to read what follows.
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Geometry, A::Error> {
                let kind: Kind = match map.next_key::<String>()?.as_deref() {
                    Some("type") => map.next_value()?,
                    _ => return Err(de::Error::missing_field("type")),
                };
                let content = if kind == Kind::GeometryCollection { "geometries" } else { "coordinates" };
                if map.next_key::<String>()?.as_deref() != Some(content) {
                    return Err(de::Error::missing_field(content));
                }
                let point = |Position(point)| Leaf::Point(point.into());
                let line = |Positions::<2>(line)| Leaf::LineString(line);
                let polygon = |OneOrMore(rings): Rings| {
                    let mut rings = rings.into_iter().map(|Positions(ring)| ring);
                    Leaf::Polygon(Polygon::new(rings.next().unwrap_or_else(|| LineString::new(Vec::new())), rings.collect()))
                };
                let leaves = match kind {
                    Kind::Point => vec![point(map.next_value()?)],
                    Kind::MultiPoint => map.next_value::<Vec<Position>>()?.into_iter().map(point).collect(),
                    Kind::LineString => vec![line(map.next_value()?)],
                    Kind::MultiLineString => map.next_value::<Vec<Positions<2>>>()?.into_iter().map(line).collect(),
                    Kind::Polygon => vec![polygon(map.next_value()?)],
                    Kind::MultiPolygon => map.next_value::<Vec<Rings>>()?.into_iter().map(polygon).collect(),
                    Kind::GeometryCollection => map.next_value::<Vec<Geometry>>()?.into_iter().flat_map(|member| member.leaves).collect(),
                };
                Ok(Geometry { kind, leaves })
            }
        }
        deserializer.deserialize_struct("Geometry", &["type", "coordinates", "geometries"], GeometryVisitor)
    }
}

/// A GeoJSON point (`GeoJsonParser.parsePoint`).
#[derive(Debug, Deserialize)]
pub struct GeoPoint {
    #[serde(rename = "type")]
    _kind: PointKind,
    pub coordinates: Position,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "Kind")]
struct PointKind;

impl TryFrom<Kind> for PointKind {
    type Error = String;

    fn try_from(kind: Kind) -> Result<Self, Self::Error> {
        if kind == Kind::Point { Ok(Self) } else { Err(format!("Expected type to be Point, got {kind:?}")) }
    }
}

/// The grid cell of a latitude or longitude, rounded with `round`, as the degrees the cell
/// starts at; `half` is 90 for latitudes and 180 for longitudes (`GeoEncodingUtils`).
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java's int cast of a number within the int range")]
fn grid(degrees: f64, half: f64, round: fn(f64) -> f64) -> f64 {
    let unit = 1.0 / (4_294_967_296.0 / (2.0 * half));
    let degrees = if degrees == half { degrees.next_down() } else { degrees };
    f64::from(round(degrees / unit) as i32) * unit
}

/// A place on the grid, as Lucene's points, or rounded up, as its query points.
pub(super) fn snapped(coord: Coord, round: fn(f64) -> f64) -> Coord {
    Coord { x: grid(coord.x, 180.0, round), y: grid(coord.y, 90.0, round) }
}

/// The cells of a place, counted from the west and from the south.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::as_conversions, reason = "degrees fill the 32 bits")]
pub(super) fn encoded(coord: Coord) -> (u32, u32) {
    let Coord { x, y } = snapped(coord, f64::floor);
    (((x + 180.0) / 360.0 * 4_294_967_296.0) as u32, ((y + 90.0) / 180.0 * 4_294_967_296.0) as u32)
}

/// The area a `geoWithin` covers.
#[derive(Debug, Clone, PartialEq)]
pub enum Region {
    /// Latitudes and longitudes on the grid (`LatLonPoint.newBoxQuery`).
    Box(RangeInclusive<f64>, RangeInclusive<f64>),
    /// A center, the radius in meters and its sort key (`LatLonPointDistanceQuery`).
    Circle(Coord, f64, f64),
    Polygons(Vec<Leaf>),
}

impl Region {
    pub fn rectangle(bottom_left: Coord, top_right: Coord) -> Self {
        let from = Coord { x: grid(bottom_left.x, 180.0, f64::ceil), y: grid(bottom_left.y, 90.0, f64::ceil) };
        let to = snapped(top_right, f64::floor);
        Self::Box(from.y..=to.y, from.x..=to.x)
    }

    pub fn circle(center: Coord, radius: f64) -> Self {
        Self::Circle(center, radius, distance_sort_key(radius))
    }

    /// Whether an indexed point is in the region. A polygon includes its outer edge and
    /// excludes the edges of its holes (`Polygon2D.contains`).
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        match self {
            Self::Box(latitudes, longitudes) => latitudes.contains(&lat) && longitudes.contains(&lon),
            Self::Circle(center, _, key) => haversin_sort_key(lat, lon, center.y, center.x) <= *key,
            Self::Polygons(polygons) => polygons.iter().any(|polygon| match polygon {
                Leaf::Polygon(polygon) => {
                    let outside = |hole| crossings(hole, lon, lat) == Some(false);
                    crossings(polygon.exterior(), lon, lat) != Some(false) && polygon.interiors().iter().all(outside)
                }
                _ => false,
            }),
        }
    }
}

impl Draft {
    /// Adds what a `geo` field indexes of a document value: its points, and all of it as one
    /// shape when the field indexes shapes. A value that is not a geometry adds nothing.
    pub(super) fn add_geometry(&mut self, mapping: &GeoMapping, doc: DocId, path: &str, document: &Document, arity: Arity) {
        let known = ["type", "coordinates", "geometries"].iter().filter_map(|key| Some(((*key).to_owned(), document.get(key)?.clone())));
        let Ok(geometry) = bsonx::with_value::<Geometry>(&Context::root(), &Bson::Document(known.collect())) else {
            return;
        };
        let column = self.0.entry(path.to_owned()).or_default();
        for leaf in &geometry.leaves {
            if let Leaf::Point(point) = leaf {
                let Coord { x, y } = snapped(point.0, f64::floor);
                column.push((doc, arity, Value::Point(y, x)));
            }
        }
        if mapping.index_shapes {
            let triangles = geometry.leaves.iter().flat_map(Triangle::of);
            // The triangles of one document are one shape.
            let own = column.iter_mut().rev().take_while(|(other, ..)| *other == doc);
            let shape = own.filter_map(|(.., value)| if let Value::Shape(shape) = value { Some(shape) } else { None }).next();
            match shape {
                Some(shape) => shape.extend(triangles),
                None => {
                    let shape: Vec<Triangle> = triangles.collect();
                    column.extend((!shape.is_empty()).then_some((doc, arity, Value::Shape(shape))));
                }
            }
        }
    }
}
