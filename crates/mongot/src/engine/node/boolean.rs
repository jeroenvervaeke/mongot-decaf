//! `BooleanQuery` on one segment: required, optional and excluded clauses, window by window.

use super::{ANY, Hits, Node, ROUNDING, float};
use crate::engine::Occur;
use crate::engine::window::{EMPTY, Mask, WINDOW, combine, contains, count, insert, is_empty, narrow, slots};

/// Scoring fewer documents than this in a window takes less time than finding out which of them
/// can be left out.
const FEW: usize = 64;
/// The matches of an optional term are collected once when it has fewer than this in a window,
/// and fewer than the second number when there are more than `MANY` clauses.
const RARE: usize = 8;
const RARE_AMONG_MANY: usize = 100;
const MANY: usize = 8;

/// A match of a clause that has few.
#[derive(Clone, Copy)]
struct Rare {
    clause: usize,
    slot: usize,
    score: f32,
}

/// `BooleanQuery`: at least `minimum` of the optional clauses have to match.
pub struct Boolean<'a> {
    pub clauses: Vec<(Occur, Node<'a>)>,
    pub(super) minimum: u32,
    /// Per window, the matches of the optional clauses that have few, in the order of the clauses.
    /// They are collected once, because looking a rare term up in every window takes longer than
    /// reading it. Their places in `clauses` hold `Nothing`.
    rare: Vec<Vec<Rare>>,
    /// What one clause finds, and the sums of the required and of the optional clauses. They
    /// are kept from window to window because filling them takes time.
    found: Hits,
    sums: Vec<(f64, f64)>,
    /// The clauses that are not optional, cheapest first, as `docs` asks them.
    order: Vec<usize>,
}

impl<'a> Boolean<'a> {
    pub fn new(mut clauses: Vec<(Occur, Node<'a>)>, minimum: u32) -> Self {
        // With many clauses, few documents can be left out by what the others can add.
        let most = if clauses.len() > MANY { RARE_AMONG_MANY } else { RARE };
        let mut rare: Vec<Vec<Rare>> = Vec::new();
        for (clause, (occur, node)) in clauses.iter_mut().enumerate() {
            let Node::Terms(terms, scorer) = node else {
                continue;
            };
            let [term] = terms.as_slice() else {
                continue;
            };
            if *occur != Occur::Should || term.density() >= most {
                continue;
            }
            term.each_window(|window, slot, posting| {
                if window >= rare.len() {
                    rare.resize_with(window + 1, Vec::new);
                }
                let score = scorer.score(float(term.freq(posting)), term.norm(narrow(window * WINDOW + slot)));
                rare.get_mut(window).into_iter().for_each(|rare| rare.push(Rare { clause, slot, score }));
            });
            *node = Node::Nothing;
        }
        let mut order: Vec<usize> =
            (0..clauses.len()).filter(|clause| clauses.get(*clause).is_some_and(|(occur, _)| *occur != Occur::Should)).collect();
        order.sort_by_cached_key(|clause| clauses.get(*clause).map(|(_, node)| node.cost()));
        Self { clauses, minimum, rare, found: Hits::default(), sums: Vec::new(), order }
    }

    fn rare(&self, window: usize) -> &[Rare] {
        self.rare.get(window).map_or(&[], Vec::as_slice)
    }

    pub(super) fn docs(&self, window: usize, accept: &Mask) -> Mask {
        let mut docs = *accept;
        let clauses = || self.order.iter().filter_map(|clause| self.clauses.get(*clause));
        for (occur, node) in clauses() {
            let found = node.docs(window, &docs);
            docs = found_or_not(*occur, &docs, &found);
            if is_empty(&docs) {
                return docs;
            }
        }
        let optional = || self.clauses.iter().filter(|(occur, _)| *occur == Occur::Should).map(|(_, node)| node.docs(window, &docs));
        let required = clauses().any(|(occur, _)| *occur != Occur::MustNot);
        match self.minimum.max(u32::from(!required)) {
            0 => docs,
            1 => {
                let mut any = EMPTY;
                self.rare(window).iter().for_each(|rare| insert(&mut any, rare.slot));
                combine(&mut any, &docs, |a, b| a & b);
                optional().for_each(|found| combine(&mut any, &found, |a, b| a | b));
                any
            }
            minimum => {
                let mut counts = vec![0_u32; WINDOW];
                for rare in self.rare(window).iter().filter(|rare| contains(&docs, rare.slot)) {
                    counts.get_mut(rare.slot).into_iter().for_each(|count| *count += 1);
                }
                for found in optional() {
                    slots(&found).filter_map(|slot| counts.get_mut(slot).map(|count| *count += 1)).for_each(drop);
                }
                let mut enough = EMPTY;
                counts.iter().enumerate().filter(|(_, count)| **count >= minimum).for_each(|(slot, _)| insert(&mut enough, slot));
                enough
            }
        }
    }

    /// The sum of [`Boolean::bounds`], added in the same order. The rare matches are in the order
    /// of their clauses, so one pass over both finds those of each clause.
    pub(super) fn bound(&self, window: usize) -> f64 {
        let mut rare = self.rare(window).iter().peekable();
        let bound = |(clause, (occur, node)): (usize, &(Occur, Node<'_>))| {
            let mut bound = if matches!(occur, Occur::Must | Occur::Should) { node.bound(window).max(0.0) } else { 0.0 };
            while let Some(found) = rare.next_if(|found| found.clause <= clause) {
                if found.clause == clause {
                    bound = bound.max(f64::from(found.score));
                }
            }
            bound
        };
        self.clauses.iter().enumerate().map(bound).sum()
    }

    /// The bounds of the clauses; 0 for those that do not score.
    fn bounds(&self, window: usize) -> Vec<f64> {
        let bound = |(occur, node): &(Occur, Node<'_>)| match occur {
            Occur::Must | Occur::Should => node.bound(window).max(0.0),
            Occur::Filter | Occur::MustNot => 0.0,
        };
        let mut bounds: Vec<f64> = self.clauses.iter().map(bound).collect();
        for rare in self.rare(window) {
            bounds.get_mut(rare.clause).into_iter().for_each(|bound| *bound = bound.max(f64::from(rare.score)));
        }
        bounds
    }

    /// The matches in a window of one of the clauses that have few.
    fn rare_of(&self, window: usize, clause: usize) -> &[Rare] {
        let rare = self.rare(window);
        let place = |clause: usize| rare.partition_point(|rare| rare.clause < clause);
        rare.get(place(clause)..place(clause + 1)).unwrap_or_default()
    }

    /// The documents among `docs` that may score above `floor`. A document that does, has in
    /// every clause it matches more than the floor without the most the other clauses can add.
    fn candidates(&self, window: usize, docs: &Mask, floor: f64) -> Mask {
        if floor == ANY || count(docs) < FEW {
            return *docs;
        }
        let bounds = self.bounds(window);
        let total = bounds.iter().sum::<f64>() * ROUNDING;
        let mut candidates = *docs;
        let mut without_optional = 0.0;
        let mut optional = Vec::new();
        for (clause, ((occur, node), bound)) in self.clauses.iter().zip(&bounds).enumerate() {
            match occur {
                Occur::Must => {
                    candidates = node.above(window, &candidates, floor - (total - bound));
                    without_optional += bound;
                }
                Occur::Should => optional.push((clause, node, bound)),
                Occur::Filter | Occur::MustNot => {}
            }
        }
        if without_optional * ROUNDING > floor {
            return candidates;
        }
        // The optional clauses with the lowest bounds do not reach the floor together, so a
        // candidate matches one of the others too.
        optional.sort_by(|a, b| a.2.total_cmp(b.2));
        let mut reach = without_optional;
        let needed = optional.iter().skip_while(|(.., bound)| {
            reach += *bound;
            reach * ROUNDING <= floor
        });
        let mut any = EMPTY;
        for (clause, node, bound) in needed {
            let least = floor - (total - *bound);
            let rare = self.rare_of(window, *clause).iter().filter(|rare| f64::from(rare.score) > least);
            rare.filter(|rare| contains(&candidates, rare.slot)).for_each(|rare| insert(&mut any, rare.slot));
            combine(&mut any, &node.above(window, &candidates, least), |a, b| a | b);
        }
        any
    }

    /// Required clauses are summed in double, optional clauses are summed in double, and the two
    /// sums are added as floats.
    pub(super) fn hits(&mut self, window: usize, accept: &Mask, floor: f64, hits: &mut Hits) {
        hits.docs = self.docs(window, accept);
        hits.scored = self.candidates(window, &hits.docs, floor);
        self.score(window, hits);
    }

    /// The same scores, of only the matches that may score above `floor`: the candidates are
    /// found first, and only they are matched against every clause.
    pub(super) fn best(&mut self, window: usize, accept: &Mask, floor: f64, hits: &mut Hits) {
        let candidates = self.candidates(window, accept, floor);
        hits.docs = self.docs(window, &candidates);
        hits.scored = hits.docs;
        self.score(window, hits);
    }

    /// Scores the documents of `hits.scored`.
    fn score(&mut self, window: usize, hits: &mut Hits) {
        if is_empty(&hits.scored) {
            return;
        }
        self.sums.resize(WINDOW, (0.0, 0.0));
        let mut rare = self.rare.get(window).map_or(&[][..], Vec::as_slice).iter().peekable();
        for (clause, (occur, node)) in self.clauses.iter_mut().enumerate() {
            while let Some(rare) = rare.next_if(|rare| rare.clause == clause) {
                if let Some((_, optional)) = self.sums.get_mut(rare.slot).filter(|_| contains(&hits.scored, rare.slot)) {
                    *optional += f64::from(rare.score);
                }
            }
            if matches!(occur, Occur::Must | Occur::Should) && !matches!(node, Node::Nothing) {
                node.hits(window, &hits.scored, ANY, &mut self.found);
                for slot in slots(&self.found.docs) {
                    if let Some((required, optional)) = self.sums.get_mut(slot) {
                        *(if *occur == Occur::Must { required } else { optional }) += f64::from(self.found.score(slot));
                    }
                }
            }
        }
        #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the double sums narrow to float, as in Lucene")]
        for slot in slots(&hits.scored.clone()) {
            let (required, optional) = self.sums.get_mut(slot).map(std::mem::take).unwrap_or_default();
            hits.set(slot, required as f32 + optional as f32);
        }
    }
}

fn found_or_not(occur: Occur, docs: &Mask, found: &Mask) -> Mask {
    let mut kept = *docs;
    combine(&mut kept, found, |docs, found| if occur == Occur::MustNot { docs & !found } else { docs & found });
    kept
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::engine::plan::plan;
    use crate::engine::{Engine, FieldName, Query};

    /// The bound of a window is the sum of the bounds of the clauses, bit for bit, also where a
    /// clause has rare matches.
    #[test]
    fn the_bound_of_a_window_is_the_sum_of_the_bounds_of_its_clauses() {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let body = |id: usize| match (id % 1000, id % 3) {
            (0, _) => "a z",
            (_, 0) => "a a b",
            _ => "a",
        };
        let documents: Vec<_> = (0..3 * WINDOW).map(|id| doc! {"_id": i64::try_from(id).unwrap(), "body": body(id)}).collect();
        engine.merge(vec![engine.analyze(&documents)]);
        let words = ["b", "z", "a"].map(|word| (Occur::Should, Query::term(&FieldName::path("body"), word)));
        let query = Query::Boolean(words.into());
        let Some(Node::Boolean(boolean)) = plan(&engine, &query, 1.0).into_iter().next() else { panic!("a boolean node") };
        assert!((0..3).any(|window| !boolean.rare(window).is_empty()), "some window has rare matches");
        for window in 0..3 {
            assert_eq!(boolean.bound(window).to_bits(), boolean.bounds(window).iter().sum::<f64>().to_bits());
        }
    }
}
