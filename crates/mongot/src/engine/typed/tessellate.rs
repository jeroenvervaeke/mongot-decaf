//! Cuts polygons into triangles as Lucene's `Tessellator` does, and refuses the polygons that it
//! refuses. Ears are cut off until nothing is left. When that gets stuck, crossings of two edges are
//! cut out, and then the rest is split in two.

mod cut;

use geo::{Coord, LineString, Polygon};

use super::geo::encoded;

/// The corners of a triangle and whether the edge after each of them is an edge of the polygon.
pub type Corners = [(Coord, bool); 3];

/// A polygon with more points than this looks for points in a triangle along a curve.
const MANY_POINTS: usize = 80;

/// The triangles of a polygon, or `None` when it has none or crosses itself.
pub fn tessellate(polygon: &Polygon) -> Option<Vec<Corners>> {
    let points = |ring: &LineString| ring.0.len();
    let size = points(polygon.exterior()) + polygon.interiors().iter().map(points).sum::<usize>();
    let mut rings = Rings { nodes: Vec::with_capacity(size * 2), curve: false };
    let mut outer = rings.ring(polygon.exterior(), 0, false)?;
    if outer == rings.next(outer) || outer == rings.next(rings.next(outer)) {
        return None;
    }
    let (mut holes, mut number) = (Vec::new(), points(polygon.exterior()));
    for hole in polygon.interiors() {
        let first = rings.ring(hole, number, true)?;
        if first == rings.next(first) {
            return None;
        }
        let place = |node: usize| (rings.at(node).x, rings.at(node).y);
        let leftmost = rings.walk(first).min_by(|a, b| place(*a).partial_cmp(&place(*b)).unwrap_or(std::cmp::Ordering::Equal))?;
        holes.push((leftmost, hole));
        number += points(hole);
    }
    let order = |node: usize| {
        let beside = rings.at(rings.previous(node)).y.min(rings.at(rings.next(node)).y);
        (rings.at(node).x, rings.at(node).y, beside)
    };
    holes.sort_by(|a, b| order(a.0).partial_cmp(&order(b.0)).unwrap_or(std::cmp::Ordering::Equal));
    for (hole, ring) in &holes {
        outer = rings.merge(*hole, ring, outer)?;
        let next = rings.next(outer);
        outer = rings.filter(outer, next);
    }
    if !holes.is_empty() {
        outer = rings.filter(outer, outer);
    }
    rings.curve = size > MANY_POINTS;
    rings.cut(outer).filter(|triangles| !triangles.is_empty())
}

/// A corner of a ring. A corner where a ring was split is there twice, with the same number.
#[derive(Debug, Clone, Copy, Default)]
struct Node {
    at: Coord,
    /// Its place along the Morton curve.
    morton: u64,
    number: usize,
    previous: usize,
    next: usize,
    /// Whether the edge to the next corner is an edge of the polygon.
    edge: bool,
    /// The nodes before and after it on the curve, while its ring is cut along it.
    down: Option<usize>,
    up: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
enum Stage {
    Ears,
    Crossings,
    Split,
}

struct Rings {
    nodes: Vec<Node>,
    /// Whether the ring that is being cut is in order along the Morton curve, since it has many nodes.
    curve: bool,
}

impl Rings {
    fn node(&self, node: usize) -> Node {
        self.nodes.get(node).copied().unwrap_or_default()
    }

    fn at(&self, node: usize) -> Coord {
        self.node(node).at
    }

    fn next(&self, node: usize) -> usize {
        self.node(node).next
    }

    fn previous(&self, node: usize) -> usize {
        self.node(node).previous
    }

    fn change(&mut self, node: usize, change: impl FnOnce(&mut Node)) {
        if let Some(node) = self.nodes.get_mut(node) {
            change(node);
        }
    }

    /// The nodes of a ring from one of them on.
    fn walk(&self, start: usize) -> impl Iterator<Item = usize> {
        std::iter::successors(Some(start), move |node| Some(self.next(*node)).filter(|next| *next != start))
    }

    /// Adds a ring, clockwise or the other way round, without points that do not matter. Its points
    /// are numbered from `number` on.
    fn ring(&mut self, ring: &LineString, number: usize, counterclockwise: bool) -> Option<usize> {
        let origin = *ring.0.first()?;
        let sum: f64 = ring.lines().map(|edge| cross(edge.start - origin, edge.end - origin)).sum();
        let points: Vec<Coord> = if (sum < 0.0) == counterclockwise { ring.0.clone() } else { ring.0.iter().rev().copied().collect() };
        let (first, count) = (self.nodes.len(), points.len());
        for (index, at) in points.into_iter().enumerate() {
            let (previous, next) = (first + (index + count - 1) % count, first + (index + 1) % count);
            let morton = interleaved(encoded(at));
            self.nodes.push(Node { at, morton, number: number + index, previous, next, edge: true, down: None, up: None });
        }
        let mut last = first + count - 1;
        if self.at(last) == self.at(first) {
            self.remove(last, true);
            last = first;
        }
        Some(self.filter(last, last))
    }

    fn remove(&mut self, node: usize, edge: bool) {
        let Node { previous, next, down, up, .. } = self.node(node);
        self.change(next, |node| node.previous = previous);
        self.change(previous, |node| (node.next, node.edge) = (next, edge));
        if let Some(down) = down {
            self.change(down, |node| node.up = up);
        }
        if let Some(up) = up {
            self.change(up, |node| node.down = down);
        }
    }

    /// Removes the points from `start` to `end` that are there twice or lie between their neighbours.
    fn filter(&mut self, start: usize, mut end: usize) -> usize {
        let mut node = start;
        loop {
            let (next, previous) = (self.next(node), self.previous(node));
            let (a, b, c) = (self.at(previous), self.at(node), self.at(next));
            let before = self.node(previous).edge;
            if b == c || a == c || ((before == self.node(node).edge || on_line(a, b, c)) && area(a, b, c) == 0.0) {
                self.remove(node, before);
                (node, end) = (previous, previous);
                if node == next {
                    return end;
                }
            } else {
                node = next;
                if node == end {
                    return end;
                }
            }
        }
    }

    /// Puts a hole in the outer ring (`eliminateHole`). Gives a node of the ring.
    fn merge(&mut self, hole: usize, ring: &LineString, outer: usize) -> Option<usize> {
        let bounds = geo::BoundingRect::bounding_rect(ring)?;
        let inside = |at: Coord| at.x >= bounds.min().x && at.x <= bounds.max().x && at.y >= bounds.min().y && at.y <= bounds.max().y;
        let (mut shared, mut leftmost): (Option<(usize, usize)>, _) = (None, None);
        for node in self.walk(outer).filter(|node| inside(self.at(*node))) {
            let Some(own) = self.walk(hole).find(|own| self.at(*own) == self.at(node)) else { continue };
            if self.at(own) == self.at(hole) {
                leftmost.get_or_insert(node);
            }
            shared = match shared {
                None => Some((own, node)),
                Some((first, known)) if own == first => Some((first, self.inner(first, known, node))),
                known => known,
            };
        }
        match (leftmost, shared) {
            (Some(leftmost), Some((_, node))) if self.node(leftmost).number >= self.node(node).number => {
                self.split(leftmost, hole, true);
                Some(if leftmost == node { outer } else { leftmost })
            }
            (_, Some((own, node))) => {
                self.split(node, own, true);
                Some(outer)
            }
            _ => {
                let bridge = self.bridge(hole, outer)?;
                let on_edge = |a: usize, b: usize| on_line(self.at(a), self.at(self.next(a)), self.at(b));
                let edge = on_edge(bridge, hole) || on_edge(hole, bridge);
                self.split(bridge, hole, edge);
                Some(outer)
            }
        }
    }

    /// Which of two nodes at the place of a corner of a hole has the hole on its inside.
    fn inner(&self, corner: usize, a: usize, b: usize) -> usize {
        let (own, next) = (self.at(corner), self.at(self.next(corner)));
        let before = |node: usize| self.at(self.previous(node));
        let (area_a, area_b) = (area(before(a), own, next), area(before(b), own, next));
        let angle = |node: usize| {
            let (to, from) = (before(node) - self.at(node), next - self.at(node));
            ((to.x * from.x + to.y * from.y) / ((to.x * to.x + to.y * to.y).sqrt() * (from.x * from.x + from.y * from.y).sqrt())).acos()
        };
        let first = if (area_a < 0.0) == (area_b < 0.0) { angle(a) < angle(b) } else { area_a < area_b };
        if first { a } else { b }
    }

    /// The node of the outer ring to connect a hole with (`fetchHoleBridge`).
    fn bridge(&self, hole: usize, outer: usize) -> Option<usize> {
        let from = self.at(hole);
        let (mut reached, mut connection) = (f64::NEG_INFINITY, None);
        for node in self.walk(outer) {
            let (a, b) = (self.at(node), self.at(self.next(node)));
            if from.y <= a.y && from.y >= b.y && a.y != b.y {
                let x = a.x + (from.y - a.y) * (b.x - a.x) / (b.y - a.y);
                if x <= from.x && x > reached {
                    reached = x;
                    if x == from.x && from.y == a.y {
                        return Some(node);
                    }
                    if x == from.x && from.y == b.y {
                        return Some(self.next(node));
                    }
                    connection = Some(if a.x < b.x { node } else { self.next(node) });
                }
            }
        }
        let start = connection?;
        if from.x == reached {
            return Some(self.previous(start));
        }
        let (mut connection, mut least, middle) = (start, f64::INFINITY, self.at(start));
        let (near, far) = if from.y < middle.y { (from.x, reached) } else { (reached, from.x) };
        for node in self.walk(start) {
            let at = self.at(node);
            let triangle = (Coord { x: near, y: from.y }, middle, Coord { x: far, y: from.y });
            if from.x > at.x && at.x >= middle.x && in_ear(at, triangle.0, triangle.1, triangle.2) {
                let tangent = (from.y - at.y).abs() / (from.x - at.x);
                let better = tangent < least || (tangent == least && at.x > self.at(connection).x);
                if better && self.is_inside(node, hole) {
                    (connection, least) = (node, tangent);
                }
            }
        }
        Some(connection)
    }

    /// Cuts the ring, or joins two rings, along a new edge from `a` to `b` and back.
    fn split(&mut self, a: usize, b: usize, edge: bool) -> usize {
        let (a2, b2) = (self.nodes.len(), self.nodes.len() + 1);
        let (copy_a, copy_b) = (self.node(a), self.node(b));
        self.nodes.push(Node { previous: b2, down: None, up: None, ..copy_a });
        self.nodes.push(Node { next: a2, edge, down: None, up: None, ..copy_b });
        self.change(a, |node| (node.next, node.edge) = (b, edge));
        self.change(b, |node| node.previous = a);
        self.change(copy_a.next, |node| node.previous = a2);
        self.change(copy_b.previous, |node| node.next = b2);
        b2
    }

    /// Puts the nodes of a ring on the curve, if there is one.
    fn sort(&mut self, ring: usize) {
        if self.curve {
            let mut order: Vec<_> = self.walk(ring).map(|node| (self.node(node).morton, node)).collect();
            order.sort_unstable();
            let order: Vec<_> = order.into_iter().map(|(_, node)| node).collect();
            for (index, node) in order.iter().enumerate() {
                let down = index.checked_sub(1).and_then(|down| order.get(down)).copied();
                self.change(*node, |node| (node.down, node.up) = (down, order.get(index + 1).copied()));
            }
        }
    }
}

fn cross(a: Coord, b: Coord) -> f64 {
    a.x * b.y - a.y * b.x
}

/// Twice the area of a triangle, negative when it turns to the left.
fn area(a: Coord, b: Coord, c: Coord) -> f64 {
    (b.y - a.y) * (c.x - b.x) - (b.x - a.x) * (c.y - b.y)
}

fn in_ear(point: Coord, a: Coord, b: Coord, c: Coord) -> bool {
    let turn = |from: Coord, to: Coord| (from.x - point.x) * (to.y - point.y) - (to.x - point.x) * (from.y - point.y);
    turn(c, a) >= 0.0 && turn(a, b) >= 0.0 && turn(b, c) >= 0.0
}

fn on_line(a: Coord, b: Coord, point: Coord) -> bool {
    let (own, line) = (point - a, b - a);
    let between = |from: f64, to: f64, at: f64| if to > from { from <= at && at <= to } else { to <= at && at <= from };
    let along = if line.x.abs() >= line.y.abs() { between(a.x, b.x, point.x) } else { between(a.y, b.y, point.y) };
    own.x * line.y - own.y * line.x == 0.0 && along
}

/// `linesIntersect`.
fn cross_each_other(a: Coord, b: Coord, c: Coord, d: Coord) -> bool {
    (area(a, b, c) > 0.0) != (area(a, b, d) > 0.0) && (area(c, d, a) > 0.0) != (area(c, d, b) > 0.0)
}

/// The bits of two numbers in turns, those of the first one lowest.
fn interleaved((x, y): (u32, u32)) -> u64 {
    let spread = |number: u32| {
        [
            (16, 0x0000_FFFF_0000_FFFF),
            (8, 0x00FF_00FF_00FF_00FF),
            (4, 0x0F0F_0F0F_0F0F_0F0F),
            (2, 0x3333_3333_3333_3333),
            (1, 0x5555_5555_5555_5555),
        ]
        .into_iter()
        .fold(u64::from(number), |bits, (by, mask)| (bits | bits << by) & mask)
    };
    spread(x) | spread(y) << 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(points: &[(f64, f64)]) -> LineString {
        LineString::from_iter(points.iter().chain(points.first()).copied())
    }

    /// The area of all triangles, which have none in common.
    fn size(polygon: &Polygon) -> Option<f64> {
        Some(tessellate(polygon)?.iter().map(|[a, b, c]| area(a.0, b.0, c.0).abs() / 2.0).sum())
    }

    const SQUARE: [(f64, f64); 4] = [(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (0.0, 4.0)];

    #[test]
    fn a_polygon_that_nobody_waits_for_is_given_up() {
        let polygon = Polygon::new(ring(&SQUARE), Vec::new());
        let stop = crate::stop::Stop::new(std::sync::Arc::new(true.into()), None);
        let mut triangles = Some(Vec::new());
        assert!(crate::stop::within(stop, || triangles = tessellate(&polygon)).is_err());
        assert_eq!(triangles, None);
        assert_eq!(tessellate(&polygon).map(|triangles| triangles.len()), Some(2));
    }

    #[rstest::rstest]
    #[case::a_square(&SQUARE, &[], Some(16.0))]
    #[case::the_other_way_round(&[(0.0, 0.0), (0.0, 4.0), (4.0, 4.0), (4.0, 0.0)], &[], Some(16.0))]
    #[case::not_convex(&[(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (2.0, 1.0)], &[], Some(6.0))]
    #[case::a_hole(&SQUARE, &[(1.0, 1.0), (2.0, 1.0), (2.0, 2.0), (1.0, 2.0)], Some(15.0))]
    #[case::a_hole_at_a_corner(&SQUARE, &[(0.0, 0.0), (2.0, 1.0), (1.0, 2.0)], Some(14.5))]
    #[case::a_spike(&[(0.0, 0.0), (4.0, 0.0), (8.0, 0.0), (4.0, 0.0), (4.0, 4.0), (0.0, 4.0)], &[], Some(16.0))]
    #[case::two_triangles_that_touch(&[(0.0, 0.0), (4.0, 0.0), (2.0, 2.0), (4.0, 4.0), (0.0, 4.0), (2.0, 2.0)], &[], Some(8.0))]
    #[case::crossing_itself(&[(0.0, 0.0), (4.0, 4.0), (4.0, 0.0), (0.0, 4.0)], &[], None)]
    #[case::flat(&[(0.0, 0.0), (4.0, 0.0), (2.0, 0.0)], &[], None)]
    #[case::one_point(&[(1.0, 1.0), (1.0, 1.0), (1.0, 1.0)], &[], None)]
    #[case::a_hole_outside(&SQUARE, &[(5.0, 5.0), (6.0, 5.0), (6.0, 6.0)], None)]
    fn a_polygon_is_cut_up_or_refused_as_lucene_does(
        #[case] outer: &[(f64, f64)],
        #[case] hole: &[(f64, f64)],
        #[case] expected: Option<f64>,
    ) {
        let holes = if hole.is_empty() { Vec::new() } else { vec![ring(hole)] };
        assert_eq!(size(&Polygon::new(ring(outer), holes)), expected);
    }

    #[test]
    fn a_polygon_of_many_points_is_cut_up_completely() {
        let at = |index: i32| {
            let (angle, radius) = (f64::from(index) * std::f64::consts::TAU / 400.0, if index % 2 == 0 { 10.0 } else { 6.0 });
            (angle.cos() * radius, angle.sin() * radius)
        };
        let star = Polygon::new(ring(&(0..400).map(at).collect::<Vec<_>>()), Vec::new());
        let expected = 400.0 * 10.0 * 6.0 * (std::f64::consts::TAU / 400.0).sin() / 2.0;
        assert!((size(&star).unwrap() - expected).abs() < 1e-6);
    }

    #[test]
    fn only_the_edges_of_the_polygon_are_marked() {
        let triangles = tessellate(&Polygon::new(ring(&SQUARE), Vec::new())).unwrap();
        assert_eq!(triangles.iter().flatten().filter(|(_, edge)| *edge).count(), 4);
    }
}
