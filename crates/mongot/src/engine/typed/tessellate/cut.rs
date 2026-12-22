//! Cutting the rings into triangles: ears first, then crossings, then a split in two.

use geo::Coord;

use super::{Corners, Node, Rings, Stage, area, cross_each_other, in_ear, interleaved, on_line};
use crate::engine::typed::geo::encoded;

impl Rings {
    /// `earcutLinkedList`. Rings still to be cut wait in a list, so deep splits need no stack.
    pub(super) fn cut(&mut self, outer: usize) -> Option<Vec<Corners>> {
        let (mut triangles, mut rings) = (Vec::new(), vec![outer]);
        while let Some(mut ear) = rings.pop() {
            self.sort(ear);
            let (mut stage, mut stop) = (Stage::Ears, ear);
            while self.previous(ear) != self.next(ear) {
                let (before, after) = (self.previous(ear), self.next(ear));
                if area(self.at(before), self.at(ear), self.at(after)) < 0.0 && self.is_ear(ear) {
                    // A slow polygon gives up when nobody waits for its index any more. Between two
                    // ears is at most one walk around the ring, which is short.
                    if crate::stop::requested() {
                        return None;
                    }
                    let edge = self.is_edge(before, after);
                    triangles.push(self.triangle([before, ear, after], [self.node(before).edge, self.node(ear).edge, edge]));
                    self.remove(ear, edge);
                    (ear, stop) = (self.next(after), self.next(after));
                    continue;
                }
                ear = after;
                if ear != stop {
                    continue;
                }
                match stage {
                    Stage::Ears => (ear, stage) = (self.filter(ear, ear), Stage::Crossings),
                    Stage::Crossings => (ear, stage) = (self.cure(ear, &mut triangles), Stage::Split),
                    Stage::Split => {
                        match self.halve(ear) {
                            Some(halves) => rings.extend(halves),
                            None if self.signed_area(ear, ear) == 0.0 => {}
                            None => return None,
                        }
                        break;
                    }
                }
                stop = ear;
            }
        }
        Some(triangles)
    }

    fn triangle(&self, [a, b, c]: [usize; 3], [ab, bc, ca]: [bool; 3]) -> Corners {
        [(self.at(a), ab), (self.at(b), bc), (self.at(c), ca)]
    }

    /// Whether no other point of the ring is in the triangle of a node and its neighbours.
    fn is_ear(&self, ear: usize) -> bool {
        let (before, after) = (self.node(self.previous(ear)), self.node(self.next(ear)));
        let (a, b, c) = (before.at, self.at(ear), after.at);
        let blocks = |node: usize| {
            let neighbours = (self.at(self.previous(node)), self.at(self.next(node)));
            in_ear(self.at(node), a, b, c) && area(neighbours.0, self.at(node), neighbours.1) >= 0.0
        };
        if self.curve {
            let own = |node: usize| [before.number, after.number].contains(&self.node(node).number);
            return !self.near(ear, &[a, b, c]).any(|node| !own(node) && blocks(node));
        }
        let others = std::iter::successors(Some(after.next), |node| Some(self.next(*node)));
        !others.take_while(|node| *node != self.previous(ear)).any(blocks)
    }

    /// The nodes on the curve that can be in the box around some points, from a node on in turns
    /// before and after it, as long as both sides have one. They come one by one, since the
    /// callers mostly stop at a node close by, and the box of a long triangle holds most nodes.
    fn near(&self, node: usize, points: &[Coord]) -> impl Iterator<Item = usize> {
        let corner = |choose: fn(u32, u32) -> u32| {
            let all = points.iter().map(|point| encoded(*point));
            interleaved(all.reduce(|a, b| (choose(a.0, b.0), choose(a.1, b.1))).unwrap_or_default())
        };
        let (from, to) = (corner(u32::min), corner(u32::max));
        let along = move |step: fn(Node) -> Option<usize>| std::iter::successors(step(self.node(node)), move |node| step(self.node(*node)));
        let mut before = along(|node| node.down).take_while(move |node| self.node(*node).morton >= from);
        let mut after = along(|node| node.up).take_while(move |node| self.node(*node).morton <= to);
        let mut first = false;
        std::iter::from_fn(move || {
            first = !first;
            if first { before.next().or_else(|| after.next()) } else { after.next().or_else(|| before.next()) }
        })
    }

    /// Whether the line between two nodes is on an edge of the polygon (`isEdgeFromPolygon`).
    fn is_edge(&self, a: usize, b: usize) -> bool {
        let covers = |from: usize, to: usize| {
            let (from, to) = (self.at(from), self.at(to));
            on_line(from, to, self.at(a)) && on_line(from, to, self.at(b))
        };
        let edge = |node: usize| {
            let (before, after) = (self.previous(node), self.next(node));
            if covers(node, after) { Some(self.node(node).edge) } else { covers(node, before).then(|| self.node(before).edge) }
        };
        let found = if self.curve { self.near(a, &[self.at(a), self.at(b)]).find_map(edge) } else { self.walk(a).find_map(edge) };
        found.unwrap_or(false)
    }

    /// Cuts out the triangles where an edge crosses the next but one (`cureLocalIntersections`).
    fn cure(&mut self, mut start: usize, triangles: &mut Vec<Corners>) -> usize {
        let mut node = start;
        loop {
            let next = self.next(node);
            let (a, b) = (self.previous(node), self.next(next));
            let (from, to) = (self.at(a), self.at(b));
            if from != to
                && cross_each_other(from, self.at(node), self.at(next), to)
                && self.is_inside(a, b)
                && self.is_inside(b, a)
                && !self.is_crossed(a, from, to)
            {
                let edge = if self.next(b) == a { self.node(b).edge } else { self.is_edge(a, b) };
                let triangle = self.triangle([a, node, b], [self.node(a).edge, self.is_edge(node, b), edge]);
                triangles.extend([triangle, triangle]);
                self.remove(node, edge);
                self.remove(self.next(node), edge);
                (node, start) = (b, b);
            }
            node = self.next(node);
            if node == start || crate::stop::requested() {
                return node;
            }
        }
    }

    /// Splits the ring along a line between two nodes that is inside it (`splitEarcut`).
    fn halve(&mut self, start: usize) -> Option<[usize; 2]> {
        let pair = self.walk(start).take_while(|_| !crate::stop::requested()).find_map(|from| {
            let others = std::iter::successors(Some(self.next(self.next(from))), |node| Some(self.next(*node)));
            let mut others = others.take_while(|to| *to != self.previous(from));
            others.find(|to| self.node(from).number != self.node(*to).number && self.is_diagonal(from, *to)).map(|to| (from, to))
        });
        let (from, to) = pair?;
        let other = self.split(from, to, self.is_edge(from, to));
        Some([from, other].map(|half| {
            let next = self.next(half);
            self.filter(half, next)
        }))
    }

    fn is_diagonal(&self, a: usize, b: usize) -> bool {
        let Node { at: from, previous: before_a, next: after_a, .. } = self.node(a);
        let Node { at: to, previous: before_b, next: after_b, number, .. } = self.node(b);
        if self.node(after_a).number == number
            || self.node(before_a).number == number
            || !self.is_inside(before_a, b)
            || !self.is_inside(after_b, a)
            || self.signed_area(a, b) >= 0.0
            || self.signed_area(b, a) >= 0.0
        {
            return false;
        }
        let turns = [(before_a, from, to), (after_a, from, to)].map(|(node, b, c)| area(self.at(node), b, c));
        let back = [after_b, before_b].map(|node| area(from, to, self.at(node)));
        from == to
            || (self.is_inside(a, b)
                && self.is_inside(b, a)
                && self.has_middle(a, from, to)
                && turns.iter().chain(&back).all(|area| *area != 0.0)
                && !self.is_crossed(a, from, to))
    }

    fn signed_area(&self, start: usize, end: usize) -> f64 {
        let (target, mut node, mut sum) = (self.at(end), self.node(start), 0.0);
        loop {
            let next = self.node(node.next);
            sum += area(node.at, next.at, target);
            if next.next == end {
                return sum;
            }
            node = next;
        }
    }

    /// The edges of a ring from a node on, as their two ends.
    fn edges(&self, start: usize) -> impl Iterator<Item = (Coord, Coord)> {
        let (mut node, mut done) = (self.node(start), false);
        std::iter::from_fn(move || {
            let next = self.node(node.next);
            let edge = (!done).then_some((node.at, next.at));
            done |= node.next == start;
            node = next;
            edge
        })
    }

    /// Whether the line from `a` to `b` starts on the inside of the ring.
    pub(super) fn is_inside(&self, a: usize, b: usize) -> bool {
        let (before, own, after, to) = (self.at(self.previous(a)), self.at(a), self.at(self.next(a)), self.at(b));
        let turn = area(before, own, after);
        if turn < 0.0 {
            area(own, to, after) >= 0.0 && area(own, before, to) >= 0.0
        } else {
            turn > 0.0 && (area(own, to, before) < 0.0 || area(own, after, to) < 0.0)
        }
    }

    /// Whether the middle between two points is inside the ring.
    fn has_middle(&self, start: usize, a: Coord, b: Coord) -> bool {
        let (x, y) = (f64::midpoint(a.x, b.x), f64::midpoint(a.y, b.y));
        let crosses =
            |(from, to): &(Coord, Coord)| (from.y > y) != (to.y > y) && x < (to.x - from.x) * (y - from.y) / (to.y - from.y) + from.x;
        self.edges(start).filter(crosses).count() % 2 == 1
    }

    /// Whether an edge of the ring crosses the line between two of its points.
    fn is_crossed(&self, start: usize, a: Coord, b: Coord) -> bool {
        let mut others = self.edges(start).filter(|(from, _)| ![a, b].contains(from));
        others.any(|(from, to)| cross_each_other(from, to, a, b))
    }
}
